# kiwi-nest design

kiwi-nest hosts single-instance apps, such as personal services and pull-request previews, on a small cluster of
machines. It is one Rust binary with three roles:

- **`kiwi-nest server`** runs once per cluster. It keeps the inventory (nodes, nests, apps, volumes) in SQLite,
  decides which node each app runs on, stores bundles, tells each node what it should be running, configures the
  cluster's ingress Caddy and serves the image registry.
- **`kiwi-nest node`** runs on each machine. It connects out to the server, runs its apps with Docker Compose, wakes
  them on request and stops them when idle, and keeps every app's data in btrfs subvolumes.
- **`kiwi-nest`** is the CLI, used from a workstation or from CI.

Each app runs as one instance on one node. There are no replicas and no failover. Apps that share data live together
in a **nest** on one node, because btrfs snapshots only work inside one filesystem: a production app and its PR
previews, or a shared dataset and the apps that mount it. A preview starts from an instant, copy-on-write snapshot of
production's data.

kiwi-nest is written from scratch. Its code and docs don't copy from or refer to other deployment tools.

## Goals and non-goals

Goals:

- Deploy to a cluster, not to a machine: `kiwi-nest deploy NAME ./bundle`, and the server picks the node.
- Nests: production, its previews and its shared data always land on the same node.
- App data in btrfs subvolumes. Previews start from instant snapshots. Backups use `btrfs send`, or tar for targets
  that ask for it.
- Scale to zero: an idle app is stopped, and a request starts it again.
- One ingress per cluster, handling TLS, basic auth, LAN-only apps and routing a domain to its node.
- Apps can call the apps they name, LAN-only ones included, through their node's gateway.
- A private image registry for the cluster.
- Install, joining nodes, and upgrades without SSH to every node.
- A web UI, and a GitHub Action for previews.

Non-goals:

- HA: replicas, failover, live migration, zero-downtime redeploys.
- Splitting one app's services across nodes.
- Hostile multi-tenancy. Whoever can deploy is trusted with the nodes.
- Building images on nodes. Images are built elsewhere and pushed.
- Kubernetes, Nomad or Swarm underneath.
- For now, moving a nest between nodes and draining a node. The design allows both (see [Later](#later)).

## Assumptions

- **Nodes** are Linux machines (amd64 or arm64) with Docker Engine and the Compose plugin, and a btrfs filesystem for
  app data. That filesystem can be a loop-mounted file on a machine whose root isn't btrfs.
- **A cluster's machines share a private network**: a LAN, a VPC, or WireGuard/Tailscale. Different environments,
  such as home and work, are different clusters.
- **The first cluster** is two or three Proxmox VMs on the LAN, with the LAN itself as the private network. One VM is
  the server and ingress, and can also be a node. The others are nodes, each with a btrfs disk or loop file for app
  data. Each node's gateway port is firewalled to the server VM.

## Architecture

```mermaid
flowchart LR
  CLI["kiwi-nest CLI / GitHub Action"]
  subgraph srv["server host"]
    S["kiwi-nest server<br/>inventory (SQLite) · scheduler<br/>bundles · API · web UI"]
    I["ingress Caddy :443<br/>TLS · basic auth · routes"]
    R["registry"]
  end
  subgraph n1["node A · btrfs"]
    A1["kiwi-nest node<br/>apps · volumes · backups"]
    G1["gateway: wake · idle"]
    P1["nest blog<br/>blog, blog-pr12, blog-pr13<br/>(snapshots of blog's data)"]
  end
  subgraph n2["node B · btrfs"]
    A2["kiwi-nest node"]
    G2["gateway"]
    P2["nest shop: shop, shop-pr4<br/>nest notes: notes"]
  end
  CLI -->|"HTTPS + token"| S
  A1 -->|"long-poll: desired state, commands, reports"| S
  A2 -->|"long-poll"| S
  S -->|"admin API: domain → node"| I
  I -->|"private network + ingress token"| G1
  I -->|"private network"| G2
  G1 --> P1
  G2 --> P2
  A1 -.->|"pull"| R
  A2 -.->|"pull"| R
```

| Term | What it is |
| --- | --- |
| Cluster | One server, plus the nodes that joined it, on one private network. |
| Node | A machine running `kiwi-nest node`. It reports what it is (architecture, memory, btrfs and disk space, labels, version) and what it's running. |
| App | A bundle (a Compose file plus files), deployed as one Compose project on one node. Its name and domain are unique across the cluster. |
| Nest | Apps and shared volumes that must share a node. It's pinned to a node when it's created, and everything that joins it goes to that node. |
| Volume | A btrfs subvolume: an **app volume** (one per named volume in an app's Compose file, owned by the app) or a **shared volume** (created on its own; apps mount it directly or as their own snapshot). |
| Ingress | The cluster's entry point: a Caddy that the server configures, on the server's host by default. |

## Bundles

A bundle is a directory, or a ZIP of one, with `compose.yaml` at its root. Its other files are mounted read-only
into the containers, so an app's code ships in the bundle and its dependencies come from images. A new version of the
code is just a new bundle. The `x-kiwi-nest` block says how the app is served and placed:

```yaml
x-kiwi-nest:
  domain: blog-pr12.example.com
  service: web            # the service that gets HTTP traffic
  port: 8080
  idle_timeout: 10m       # 0 = always on
  auth:                   # optional basic auth, checked at the ingress
    - { user: preview, hash: "$2y$..." }
  shared:                 # optional shared volumes
    corpus: { target: /corpus, mode: snapshot }   # snapshot | ro (default) | rw; services: [web] limits it
  nest: blog              # optional; usually worked out (see below)
  arch: arm64             # optional placement constraints
  node_labels: { disk: ssd }
  backups: false          # optional: skip scheduled backups (previews)
  access: lan             # optional: public (the default), or lan: only clients on the cluster's LAN
  uses: [cms]             # optional: apps it calls, at http://cms.internal:7383 (see the gateway)

services:
  web:
    image: registry.example.com/blog-deps:3
    volumes: [ "./site:/app:ro", "data:/var/lib/blog" ]
    mem_limit: 256m
volumes:
  data: {}                # becomes a btrfs subvolume for this app
```

- **A restricted Compose subset is accepted.** kiwi-nest refuses builds, privileged mode and host namespaces,
  published ports (it assigns its own on loopback), external or custom-named networks and volumes, and absolute host
  paths unless the node allows them. `restart: always` becomes `unless-stopped`, so Docker doesn't wake an app that
  kiwi-nest stopped for being idle. In detail:
  - Service settings are checked against a list of known keys, and anything else is refused, so a new Compose
    feature stays refused until someone looks at it. Also refused: `container_name`, added capabilities, devices,
    `security_opt`, `sysctls`, `deploy` (use `mem_limit` and `cpus`), `extends`, `profiles`, `configs` and
    `secrets`, `include`, YAML tags, and log drivers other than `json-file` and `local`. Anchors and merge keys
    work.
  - A mount's source is a declared named volume, a path in the bundle (`./site`, always read-only), a `tmpfs`, or a
    host path under one of the node's `--allow-host-path` directories. Anonymous volumes are refused, because every
    byte of app data must be a volume kiwi-nest owns. A missing source is an error rather than created.
  - **No variable interpolation.** Compose runs with an empty environment (apart from what Docker itself needs) and
    no `.env` file, and a `$` in the bundle must be written `$$`. So the node's environment never leaks into an app,
    and a bundle means the same thing on every node. Configuration goes in the bundle, for example in an
    `env_file`.
  - `x-kiwi-nest` needs `domain`, `service` and `port`. `idle_timeout` defaults to `0` (always on), so forgetting it
    never stops a production app; previews set it. `backups` defaults to `true`, so scheduled backups include an
    app unless it says otherwise; previews can. `access` is `public` (the default) or `lan` (see the ingress).
    `uses` lists app names, each once. Unknown keys are refused, which catches typos.
  - A shared volume is mounted into every service, or only those its `services` list names (which must exist). Its
    target can't be where the service already mounts something, or where another shared volume lands.
  - Every problem in a bundle is reported at once, each with where it is (`services.web.ports: …`).
- **Generated files.** The node writes its own Compose file from the bundle. In it, every named volume becomes a bind
  mount of that app's subvolume, each shared volume a bind mount of the shared subvolume (read-only for `ro`) or of
  the app's own snapshot of it, and only the routed service gets a port, bound to `127.0.0.1`. An app that `uses`
  others gets a host entry for each, `NAME.internal`, pointing at the node's internal gateway, in every service
  with a network of its own (replacing any entry of the bundle's for that name). The generated file is kept outside
  the bundle's directory, so a writable mount can't change it.
- **Redeploying updates in place.** `deploy` on an existing app replaces its bundle: the node stops the old project
  and starts the new one (brief downtime). The app's volumes stay. `--create-only` refuses if the app exists.
- **Reading a bundle safely.** A ZIP is checked entry by entry before anything is written, and a directory is read
  by the same rules. Only plain files and directories are accepted: no symlinks, devices, FIFOs or sockets, no
  absolute paths or `..`, no duplicate names, nothing that's both a file and a directory, and no encrypted entries.
  There are limits on the ZIP's size, the number of entries, each file's size and the total expanded size, and
  sizes are counted as the data is decompressed, so a ZIP that lies about them is caught. Files keep only their
  executable bit. A bundle's digest covers its paths, contents and executable bits, so the same files give the same
  digest from a ZIP or a directory.
- **On the node,** each app is one Compose project named `PREFIX` + app name, where every node has its own prefix
  (`kn-` by default), so several nodes can share one Docker Engine in tests. The routed service is published on a
  loopback port from the node's range, kept across redeploys. The node's files:

  ```text
  STATE/state.json                 apps (generations, ports, status, subvolume IDs) and shared volumes, written
                                   atomically
  STATE/staging/                   uploads and bundles being checked
  STATE/apps/APP/bundle-GEN/       the extracted bundle of APP's generation GEN
  STATE/apps/APP/compose-GEN.yaml  the Compose file generated from it, outside the bundle
  ```

  Each app's operations go through one task of its own, so they never overlap. A deploy cut off by a node restart is
  recorded as failed. A redeploy that fails before the old project is stopped (its files can't be written, or `down`
  fails) leaves the old generation's bundle, file and record in place, since its containers may still be running;
  one that fails after that leaves the new generation as a failed app.
- **The standalone node's API** (steps 1 to 3, before the server existed; still there for development) listens on
  loopback only and has no tokens. It answers only requests whose `Host` is `localhost`, `127.x.x.x` or `[::1]` and
  that carry no `Origin`, so a web page can't reach it by rebinding its DNS name to 127.0.0.1. Besides deploy, list,
  inspect, logs and delete, it has `suspend` and `resume` (step 3). A node's gateway (`--gateway-listen`,
  `127.0.0.1:7381` by default), standalone or joined to a server, is on loopback too; a node joined to a server
  also listens for the ingress on its private address (`--ingress-listen`, see the gateway).
- **An app's status** is kiwi-nest's view of it: `deploying`, `running`, `idle` (stopped for being idle, or its last
  start failed; a request starts it), `suspended` (stopped on purpose; only `resume` starts it) or `failed` (its last
  deploy failed). `inspect` also shows the app's open requests through the gateway.

## Volumes and snapshots

```text
VOLUMES/                         one btrfs filesystem per node
  apps/APP/VOL/                  subvolume: APP's named volume VOL
  shared/NAME/data/              subvolume: shared volume NAME
  shared/NAME/snaps/APP/         subvolume: APP's writable snapshot of NAME
  backups/apps/APP/STAMP/        read-only snapshot sets kept as parents for incremental sends (see Backups)
  backups/volumes/NAME/STAMP/
```

- **The node agent calls the btrfs ioctls directly** (create, snapshot, destroy) through `libc`, with no
  `btrfs-progs`. It runs as root, which is no more power than controlling Docker already gives, so it needs no helper
  process. `--volumes-dir` must be on btrfs and reached without symlinks, or the node refuses to start.
- **Every path is opened one component at a time without following symlinks**, from `/`, and the ioctls act on those
  file descriptors, so a symlink anywhere on the way is refused rather than followed.
- **The check before every start.** Each mount must be reached without symlinks, be a writable subvolume (inode 256,
  `statfs` says btrfs) of the node's filesystem (by UUID), and have the subvolume ID the node recorded for it. So a
  volume swapped for a symlink, a plain directory, a mount or another app's subvolume is refused, and the app isn't
  started. A recorded volume that's missing is refused too, never quietly recreated empty. On a redeploy the check
  runs before the old generation is stopped (a failure leaves it running) and again right before the start.
- **Nothing half-made is ever in place.** A new subvolume, or a set of them, is made under a staging name beside its
  place (`.new-NAME`, which no app or volume name can be) and renamed into place with `RENAME_NOREPLACE`, so it never
  replaces anything. A crash leaves at most a staging leftover, destroyed before that name is staged again and when
  the node starts. A subvolume found in place but not recorded (kept with `--keep-data`, or moved into place just
  before a crash) is adopted by the next deploy, which records its ID.
- **Previews from production: `deploy blog-pr12 ./bundle --from blog`.**
  - For each named volume that both bundles declare, blog's subvolume is snapshotted as blog-pr12's. The others
    start empty. blog must be deployed on the same node, and not be in the middle of its own first deploy (which may
    be waiting on another app's snapshots, so waiting on it could deadlock).
  - The snapshots are made by blog's own task, so they never overlap blog's deploys or deletes. If blog has running
    containers, they're paused for the few milliseconds the snapshots take (`docker compose pause`), so all of its
    volumes are captured at one instant, like a power cut. Databases recover from that the way they recover from a
    crash.
  - They're always unpaused afterwards, even when a snapshot fails, and unpausing is retried. A flag in blog's record
    is set while it's paused, so a node that dies in between unpauses blog when it starts. If unpausing still fails,
    the deploy fails and blog's record says its containers may be paused.
  - The whole set is made in a staging directory and moved into place together, so a failure part way (one volume
    snapshotted, the next not) leaves nothing, and the next try starts again.
  - The preview's snapshots share disk space with production's data until either side writes.
  - Only the first deploy snapshots: the one that makes `VOLUMES/apps/blog-pr12`, for an app with no recorded volumes.
    Later deploys keep the preview's data and say that `--from` was ignored, so CI can pass it on every push. If an
    app with recorded volumes finds its directory gone (removed, or the filesystem not mounted), the deploy is refused
    and the running generation stays; nothing is made again, empty or from `--from`. Deleting the app starts over.
- **Shared volumes**: `kiwi-nest volume create corpus`, then fill it, for example with
  `kiwi-nest volume load corpus ./dir`, or from an app that mounts it read-write. An app mounts a shared volume
  `ro` (read-only), `rw` (read-write; every app mounting it sees the writes) or `snapshot` (its own writable copy,
  made on the first deploy that mounts it, and kept across redeploys).
  - `volume load` replaces the contents with a directory (or a ZIP) of plain files, read by the bundle reader's rules
    under larger limits. It fills a new subvolume beside `data`, syncs it, and swaps the two with `RENAME_EXCHANGE`,
    so the volume is always all old or all new; the new subvolume's ID is recorded before the swap, so a restart can
    tell whether it happened. It's refused while an app mounts the volume `ro` or `rw`. Snapshots keep what they had.
  - Each shared volume has a lock: deploys that mount it hold it shared (from making their snapshots until their
    containers are up), and `volume` commands that change it hold it exclusively, so a load or delete never runs
    under a deploy.
  - `volume list` and `volume inspect` show who mounts each volume, its snapshots, and anything wrong on disk.
- **Deleting.** Deleting an app deletes its own subvolumes: its volumes and its snapshots of shared volumes.
  `--keep-data` keeps them, so a redeploy of the same name gets them back. A shared volume can't be deleted while any
  app mounts it or any snapshot of it exists, even a kept one. `volume delete-snapshot NAME APP` deletes one, and is
  refused while APP is deployed and mounts that snapshot.
- Docker named volumes aren't used at all, so every byte of app data is a subvolume that can be snapshotted, backed up
  and moved. Files keep the owners the containers gave them; snapshots, backups and restores keep owners and modes.
- **Space.** Every few minutes (`--usage-interval`, 5 minutes by default) and soon after its state changes (at most
  once a minute), a node measures what each app volume, shared volume and snapshot takes: each regular file's extents
  (`FS_IOC_FIEMAP`, as `btrfs filesystem du` counts them), and which of them the kernel marks shared. So a preview
  made `--from` production shows the size of its data and the little it holds on its own. The walk reads only
  metadata, opens nothing it hasn't checked is a regular file (non-blocking, without following symlinks), stays
  within the subvolume and counts hard links once. Subvolumes that can share data are also measured together,
  counting shared extents once: an app, the apps made `--from` it, the shared volumes any of them mount, and those
  volumes' snapshots. Data is only shared through those snapshots (and the backups' read-only sets, counted on
  their own), so each such group lies within one nest, and a nest's disk use is the sum of its groups'. Sizes are
  before compression, and metadata isn't counted. Quota groups would give exact numbers, but they slow btrfs down
  and have to be enabled on the filesystem (see D27).
- **Without root** (tests, a development node), creating subvolumes and snapshotting your own still work, but the
  kernel only lets other users destroy a subvolume on a filesystem mounted with `user_subvol_rm_allowed`. Otherwise
  the node empties the subvolume and removes it with `rmdir`, which the kernel allows for an empty one.

## Nests and placement

- **An app's nest** comes from the nest it's already in (a redeploy), its `--from` app's, the nest of each shared
  volume it mounts, the nest of each app it `uses` (which must exist, and isn't itself), and an explicit `nest:`. If those name two different nests, the deploy is refused before
  anything is saved, saying which two disagree. With none of them, the app is in the nest named after it. A shared
  volume is in `--nest`, or the nest named after it (a volume whose name can't name a nest needs `--nest`). Nests
  are known by name, so an app or volume that names a nest that exists joins it: `nest: shop` puts `shop-admin`
  with `shop`.
- **A nest exists while it has members**: apps and shared volumes that aren't deleted (one being deleted still
  counts, as its data is still on the node). Once the last one is gone, the nest is only history, and the next
  app or volume to name it places it again, maybe elsewhere.
- **Placement only happens for a new nest**, in two steps:
  1. **Filter.** A node qualifies if it's online and not cordoned, has the right architecture, has every label the
     bundle asks for (`node_labels`), and allows any host paths the bundle mounts.
  2. **Score** by memory headroom: the node's memory, minus a reserve (`--memory-reserve`, 512 MiB by default),
     minus the `mem_limit` of always-on apps, minus half (`--idle-memory-factor`) the `mem_limit` of apps that idle
     out. A service without a limit counts as 256 MiB. Ties go to more free btrfs space, then to fewer apps, then
     to the name.

  `--node NAME` chooses the node outright, though the filter still applies: `--node` can't put a new nest on a
  cordoned node or one of another architecture. Being online is the one part `--queue` waives, so a nest can be
  queued for an offline node. A new nest that no node has the memory headroom for still goes to the best node (or
  the one `--node` names), and the deploy warns, saying which of the two it was. If no node qualifies, the deploy says why each one doesn't. `inspect` shows the
  node, the nest, how the app came to be in it (`through --from blog`), and why the nest's node was chosen, as
  recorded when the nest was placed (`the most memory headroom: 3.1 GiB (others: b 1.2 GiB); not eligible: c
  (cordoned)`).
- **Once a nest is placed, it stays.** A new member goes to the nest's node even when that node is full; the deploy
  warns instead of failing, with the node's headroom and what it's made of. `--node` naming another node is
  refused, as a nest never splits. A cordon only keeps new nests away: a cordoned node's nests still take new
  members. A member must still be able to run there, though: one needing another architecture, a label the node
  lacks, or a host path it doesn't allow is refused.
- **Labels** come from the node itself (`kiwi-nest node --label disk=ssd`) and from the server (`kiwi-nest node
  label NODE disk=ssd`, `disk-` to remove one); the server's win.
- `nest list` shows each nest's node, apps, volumes and memory, and why it's where it is; `node list` shows each
  node's headroom as placement counts it, its labels and whether it's cordoned.

## Server and nodes

- **Nodes connect out.** Each node long-polls the server's API over HTTPS (normally through the ingress) with its own
  token. Nodes need no inbound port except the gateway, and they work behind NAT.
- **Joining.** `kiwi-nest node --server URL --join-token TOKEN` swaps a one-time join token for the node's own token
  and its ingress token (see the gateway) on its first start, and keeps them with the server's URL in
  `STATE/agent.json` (mode 0600), so later starts need neither. It also gets its registry credential (see
  [Images](#images)), and a new one every time it starts. A node that joined but never polled (it didn't get
  the answer) may join again under its name with a new join token, and gets a new ingress token too. A node that
  joined before the server gave out ingress tokens asks for its own (`GET /agent/ingress-token`) when it starts
  with `--ingress-listen`. The server's URL is normally its API domain through the ingress, over HTTPS;
  `--ca-cert FILE` adds a root to trust, such as the ingress's internal CA. `kiwi-nest node join URL --token` does
  the join itself before it installs the node's service (see [Install and upgrades](#install-and-upgrades)), so a
  bad token fails there, and the service starts already joined.
- **Desired state for what's deployed.** For each node, the server keeps the list of apps and shared volumes it
  should have, each with a bundle digest and a generation number. Every change to a node's desired state bumps the
  node's sequence number, and the entry records the number it changed at. A poll carries the number of the last
  poll the node got and returns the entries that changed after it; a node that has just started asks from 0 and
  gets its whole desired state. Entries are states, not steps: an app redeployed twice while its node was offline
  arrives once, at its latest generation, and a bundle no entry refers to any more is deleted. A name's generations
  only ever grow, even across a delete, so a node can't mistake a new app for one it has applied.
- **Applying.** The node applies one change at a time per app (or shared volume), always the latest it has, and
  downloads bundles by digest, checking the digest. It records each change it finishes, done or failed, with its
  generation in `agent.json` before reporting it, so a change it gets again never runs twice; a change cut off by a
  restart wasn't recorded, so it runs again, once, when the node is back. A deploy `--from` another app or mounting
  a shared volume waits for that app's or volume's earlier changes; deletes and volume changes wait for every
  earlier change. A change whose bundle can't be downloaded yet is retried. Each poll reports the node's facts
  (architecture, memory, btrfs space including unallocated, disk space, labels, version), each app's generation,
  state and error, its last request and open requests through the gateway, the space its volumes take (see
  [Volumes and snapshots](#volumes-and-snapshots)), and the changes it has finished. A node that finishes a change also sends a report at once on a route of its
  own, beside its open poll (never cancelling it, so a command on its way can't be lost), and reports carry a
  serial, so one that arrives late never replaces a newer one. A node that has applied generations beyond what the
  server records (its database restored from an older backup) moves the server's generations up to them. A node that was offline catches up when it reconnects: nothing
  needs re-sending, and nothing runs twice.
- **Commands for one-off actions** (inspect, logs, suspend, resume, back up now, …) return their result through the
  same link. Each is handed out in at most one poll response, in the same transaction that marks it delivered. The
  node runs it in a task of its own (so its polls carry on while a resume waits for an app, or logs stream), lists it
  in each report until its result is sent, and sends the result, or streams the output for logs, back to the server,
  which passes it to the caller. A delivered command that the next report doesn't list (its response was lost, or the
  node restarted) has failed, and the caller is told; a command whose caller gave up before it was handed out is
  cancelled, so it never runs late; a caller stops waiting as soon as the node goes offline. Only the newest of a
  node's polls hands anything out.
- **Commands are kept for 30 days** once finished (done, cancelled or lost), as each app's history, and pruned when
  the server starts and every hour. A month answers "what happened to this app lately" and covers the gap between a
  problem and someone looking into it, while the table stays small (a scheduled backup a day for each of a few dozen
  apps is about a thousand rows); what must last longer is elsewhere (deploys are generations, backups are in their
  targets). Inspects are the exception: the CLI and the web UI run them all the time, they change nothing and no
  history shows them, so a finished one is kept for a day. Each command records its action's kind, and the index each
  app's history reads leaves inspects out, so however many there are, the history never steps over them.
- **Online** means the node has a poll open, or polled within `--offline-after` (15 seconds).
- **`deploy` waits until the node reports the new generation**, then prints the result. The server saves the deploy
  and answers at once; the CLI then follows the change (`…/changes/GENERATION`, a long poll of its own) until the node
  reports it done or failed, through server restarts and node outages, saying so if the node goes offline. If the
  target node is offline, `deploy` refuses up front and saves nothing, so CI fails rather than waits; `--queue`
  overrides that, and returns once the deploy is saved. A deploy followed by another before its outcome was seen
  (two pushes in a row) says so and succeeds, since the app is the later one's now. Deletes and `volume
  create|load|delete` work the same way.
- **The server owns names and domains.** It reserves both, in the transaction that changes the desired state, so two
  apps can never claim the same domain on different nodes. A deleted app keeps its name and domain until its node
  reports the delete done, or the node is forgotten.
- **Choosing a node** is by nest: see [Nests and placement](#nests-and-placement).
- **Storage.** The server keeps SQLite (`rusqlite` with SQLite bundled, so the static musl build needs no system
  library) for nodes, nests, apps, volumes, generations, tokens, the web UI's users and sessions, and command history (each
command with what it acts on and who asked), on a thread of its own, in WAL
  mode with `synchronous = FULL`, so whatever the server has answered for survives a crash. Bundles are files named by
  digest; each app's current bundle is kept until the app is deleted. An upload is checked by the node's rules before
  anything is saved, and only moved into the store by the transaction that saves the change, so a refused deploy
  leaves nothing. Each node keeps a small state file of what it has applied.
- **Tokens**, stored only as hashes: admin tokens; deploy tokens limited to name patterns (for example `blog-pr*`
  for a repository's previews), which may also name apps they may use as `--from` (`blog`), or call through
  `uses`, without being able to change them, and may mount shared volumes `ro` or `snapshot` but not `rw`; node tokens, which `node forget`
  revokes; one-time join tokens. The first start of a server prints its first admin token, once. The last admin
  token can't be revoked. Each node's ingress token (`kni_…`) is the exception: the server keeps it as it is, since
  the ingress's configuration needs it. Each node's registry credential (`knr_…`) is kept as a hash, and only
  pulls.
- **A forgotten node is kept as a tombstone**: its row, marked forgotten, and its token's hash, revoked but not
  deleted. Without them the server couldn't tell a forgotten node coming back from a request with a wrong or unknown
  token, and so couldn't give it the explicit "forgotten" answer that makes it take its apps down. A tombstone is
  never attached to anything again, and its name is free: node names are unique only among nodes that aren't
  forgotten.
- **The CLI's clusters** are in `~/.config/kiwi-nest/clusters.json` (mode 0600): each a server URL, a token and
  optionally a CA certificate to trust (`cluster add NAME URL --ca-cert FILE`), and which is current. CI can pass
  `--server` and `--token` (or `KIWI_NEST_SERVER` and `KIWI_NEST_TOKEN`) instead.
  `--node-api` still talks to a standalone node.

## Gateway: wake on request, stop when idle

- **Each node runs a gateway**, a reverse proxy built on `hyper`, keyed by Host, whose upstreams are the apps'
  loopback ports.
- **It listens on the node's private address for the ingress** (`--ingress-listen ADDR`, such as `10.0.0.5:7382`;
  a specific address, since the node reports it and the ingress dials it), and only accepts requests that carry
  the node's ingress token in a `Kiwi-Nest-Ingress` header, so a machine on the private network can't skip basic
  auth or wake an app. Anything else there (no token, a wrong one, or two) gets 403 before the request is looked
  at, whatever its host. The token is compared in constant time and removed before the request goes on, so an app
  never sees it. The loopback listener (`--gateway-listen`) needs no token: whatever runs on the node can reach the
  apps' loopback ports anyway.
- **Routing.** The Host is compared case-insensitively, without its port or a trailing dot. The method, path, query,
  headers (bar hop-by-hop ones) and body are passed on unchanged, Host included; HTTP/1.1 upgrades such as WebSockets
  become a byte stream between the client and the app. Unknown hosts get 404.
- **Forwarding headers.** `X-Forwarded-For`, `-Proto` and `-Host` are passed on only from requests that carried the
  ingress token, since the ingress sets them (Caddy replaces a client's unless it comes from a `--trusted-proxy`,
  and then appends to it, taking the client to be the rightmost address that isn't a trusted proxy).
  On any other request they're replaced with what the gateway saw: the peer's address, `http`, and the Host.
  `Forwarded`, `X-Forwarded-Port` and `X-Real-IP`, which Caddy would pass on as the client sent them, are removed
  by both the ingress and the gateway.
- **A request to a stopped app starts it.** Concurrent requests share one start, which checks the app's mounts (as
  before every start), runs `docker compose start` (or `up`, if some containers are missing) and waits for healthchecks and a TCP connection. A browser page load
  that isn't ready after about a second gets a small "starting" page, which reloads itself when the app is up or
  shows an error if it fails. Other requests wait.
  - **Each app has a gate**: its phase (busy deploying or being adopted, starting, ready, stopping, stopped, failed
    with a cooldown, suspended, broken, gone) and its open leases, behind one lock, with a watch channel that
    waiting requests follow. The gateway only reads the gate and asks for a start; the start itself, like every
    stop, deploy and delete, runs in the app's own task, so they never overlap, and a client that disconnects only
    drops its own wait.
  - **Ready** means `docker compose start` has finished; every container is running and, if it has a healthcheck,
    healthy (one-off services may have exited 0, but the routed one must run); and the app's loopback port accepts a
    connection and doesn't close it within 100 ms (a published port can accept for a container that isn't
    listening, then drop the connection). A container that's restarting, unhealthy, paused or exited with an error
    fails the start straight away. Starts time out after `--start-timeout` (2 minutes).
  - **The starting page** is a `GET` with `Sec-Fetch-Mode: navigate`, answered with 503, `Retry-After: 2` and
    `Cache-Control: no-store`. It's self-contained, and polls the same URL once a second with a `Kiwi-Nest-Status`
    header, which the gateway answers itself (`{"state": "starting" | "ready" | "failed" | "suspended" |
    "unavailable"}`) and never passes to the app. A poll starts a stopped app (a page is waiting for it) but never a
    failed one. The page reloads only on `ready`; anything else shows a message and stops polling, so a failed start
    can't turn into a reload loop. The error pages have no script at all.
- **Idle apps are stopped.** Each request holds the app until its response finishes, streams and WebSockets included.
  Once `idle_timeout` has passed with nothing open, the app gets `docker compose stop`, which frees its memory and
  keeps its containers and data. Only HTTP traffic counts as activity; background work needs `idle_timeout: 0`.
  A reaper checks every second; taking a lease and deciding to stop happen under the gate's lock, so a request can't
  slip in between. The timeout counts from the last lease's end, or from when the app came up. A lease's start and
  end are also the app's last activity, which nodes report with its open requests (kept in memory, so it's unknown
  again after the agent restarts).
- **Suspend and resume.** `suspend` stops an app and keeps it stopped: requests get 503 rather than starting it. It's
  refused while the app has open requests. `resume` starts an app whatever stopped it (suspended, idle, a failed
  start or a failed deploy) and returns once it's ready. `delete` breaks open leases: their responses and WebSockets
  are cut off.
- **Failures.** A failed upstream connection (refused, or closed before a response) returns 503, isn't retried, and
  marks the app for recovery: the next request runs a start, which finds a running app ready at once or brings a
  stopped one back. A failed start is followed by `docker compose stop`, so Docker's restart policy doesn't keep a
  crashing app going, and requests are refused for `--start-cooldown` (15 seconds) before one may try again; an
  explicit `resume` skips the cooldown. The app shows as `idle`, with the start's error.
- **Calls between apps.** Apps are separate Compose projects with networks of their own, so one can't reach
  another directly, and going out through the ingress doesn't work for LAN-only apps: a container's connection to
  its own host comes from its Docker network, not the LAN. So an app lists the apps it calls (`uses: [cms]`), and
  calls them at `http://cms.internal:7383` through its node's gateway, which wakes an idle callee as for any
  request (D34).
  - **The internal listener** (`--internal-listen`) is on an address of the host that containers reach: by default
    (`auto`) Docker's bridge (`docker0`, such as `172.17.0.1`), port 7383, if Docker has one and the port is free;
    otherwise calls between apps are off and the node says so, as does a deploy that `uses` others (refused). An
    address given outright must work, and can't be loopback or unspecified. `off` turns it off. The generated
    Compose file's `NAME.internal` entries name the address, and the bundle names the port, so nodes should keep
    the default; the dev cluster's two nodes share one bridge, so b's is 7384.
  - **The caller is known by its address.** When an app that uses others becomes ready (deployed, started,
    adopted), its node looks up the subnets of its project's networks (`docker network ls` and `inspect`), and
    the gateway takes a request there as that app's if its peer is in one of them, and the app is ready. Any other
    change of phase forgets them, since a network is only removed (and its subnet given to another project) once
    the app's containers are down. A container's connection to its own host is delivered locally, never
    masqueraded, so the peer is its address on its network; no header changes it.
  - Each request goes to `NAME` if the caller lists it in `uses` and it's on the node (`403` or `404` otherwise,
    saying which), with its forwarding headers replaced as on loopback (`X-Forwarded-Host: cms.internal:7383`).
    The callee's basic auth and access are the ingress's, so they don't apply: listing an app in `uses` is what
    lets an app call it. Requests from anything that isn't a running app that uses others get `403`, and other
    hosts `404`.
  - The caller and callee share a node because the caller joins the callee's nest (see [Nests and
    placement](#nests-and-placement)). A deploy token may only deploy an app that uses one it may manage or name as
    `--from`, so a repository's previews can't call into another's apps.
  - A service must be on a network that isn't `internal: true` to reach the host, and a host firewall must let the
    apps' networks reach the port (`ufw` drops them by default).
- **When the node agent restarts**, it adopts each app from its containers, and nothing that's running is restarted.
  Requests wait while it looks.
  - All running (healthy or not, or one-off services exited 0): ready.
  - Nothing running: stopped, until a request; an always-on app is started.
  - Partly running: stopped and suspended, with an error saying so, since nothing knows what it was in the middle of.
  - A suspended app stays suspended (and is stopped if something started it); a failed deploy stays failed.

## Ingress

- **One Caddy per cluster**, on the server's host by default, started by its own service with nothing but its admin
  API on loopback (`--caddy-admin`, `http://127.0.0.1:2019` by default). The server (`kn-server`'s `ingress`)
  generates Caddy's whole JSON configuration from its store and loads it through the admin API: at startup, after
  each change (a deploy or delete saved, a node joining, a report), and every `--ingress-sync` (10 seconds). Each
  time it first reads Caddy's configuration back (`GET /config/`) and loads its own (`POST /load`) only if they
  differ, so a restarted Caddy gets its routes back within one interval and an unchanged one is never reloaded.
  Caddy is told not to save the configuration (`persist: false`), since it holds the nodes' ingress tokens; the
  server always has it. Without `--ingress` (the default, `none`), the server configures no ingress.
- **Routing.** Each domain goes to its node's gateway at the ingress address the node reported, with the node's
  ingress token set in `Kiwi-Nest-Ingress` (replacing any a client sent). Moving an app changes one upstream; DNS
  doesn't change. Responses are flushed as they come (streams, server-sent events), and WebSockets pass through.
  Every change in the cluster reloads Caddy, and a reload closes the old configuration's upgraded connections, so
  they're given a long `stream_close_delay` (24 hours). So a WebSocket opened before a redeploy that removes a
  basic-auth user can stay open for up to a day; a delete still cuts it off at the gateway. Caddy lets go of idle
  connections to a gateway after 20 seconds, before the gateway's 30-second limit for a request's headers closes
  them. An app is routed while it's active; its route goes when its
  delete is saved. One whose node hasn't reported an ingress address, or whose basic-auth users aren't known (see
  below), isn't routed, and the server logs why. Unknown hosts get 404 from Caddy itself (over HTTPS, a host with
  no certificate fails the handshake instead).
- **Basic auth is checked by Caddy** (bcrypt, with Caddy's cache of verified credentials), so an unauthenticated
  request never reaches a node or wakes an app. `x-kiwi-nest.auth` takes bcrypt hashes only (`$2a$`, `$2b$` or
  `$2y$`, a cost from 04 to 31, and 53 characters of bcrypt's base64), user names without `:`, spaces, control
  characters, `{` or `}` (which Caddy would read as placeholders), and no user twice: the checker refuses anything
  Caddy would refuse, since one bad entry would make Caddy refuse the whole cluster's configuration. The server
  keeps each app's users and hashes for the ingress, and the API never returns them. An app deployed before the
  server kept them gets them from its stored bundle when the server starts; one whose bundle can't be read isn't
  routed until it's deployed again, rather than routed without its auth. The `Authorization` header is passed on to
  the app.
- **LAN-only apps** (`x-kiwi-nest.access: lan`) are served only to clients on the cluster's LAN, the server's
  `--lan-cidr` ranges (repeatable, such as `192.168.50.0/24`), so one ingress can serve public apps through a tunnel
  and private ones on the LAN whatever name a request uses (D33). Before such a domain's own route, the ingress has
  one that matches the TCP peer (Caddy's `remote_ip`) outside the ranges and answers exactly as for an unknown host
  (404, the same body), so a refused request never meets basic auth, never reaches a node or wakes the app, and
  can't tell the name is served from the answer. Over HTTPS the handshake can still tell: with per-name
  certificates (`acme`) a served name has one and an unknown name doesn't, while a wildcard covers both.
  - The peer is a connection's address, which no header changes: a request through a proxy or tunnel comes from the
    proxy, and a Cloudflare tunnel's connector on the ingress's host from `127.0.0.1`. So the ranges must leave out
    every proxy and connector, loopback included when one runs on the ingress's host. A `--trusted-proxy` inside a
    LAN range is refused when the server starts, since the requests it brings in would look local.
  - A LAN-only deploy is refused by a server without an ingress or without `--lan-cidr`. If the ranges are removed
    later, LAN-only apps are refused to everyone (an access the server doesn't know, likewise), never served to
    anyone. A standalone node has no ingress and ignores the setting.
  - `--infra-access lan` does the same for the API's domain (and the web UI on it) and the registry's, so nodes, the
    CLI and `docker push` must then reach them from the LAN (a GitHub-hosted runner can't). The server's own
    listener on loopback is unaffected.
  - `inspect`, `list` and the web UI show which apps are LAN-only; `deploy --access` and the Action's `access`
    input change it (D32).
  - An app that calls a LAN-only app, such as a public site rendering pages from a private CMS, lists it in `uses`
    and calls it through its node's gateway (see [the gateway](#gateway-wake-on-request-stop-when-idle)), rather
    than through the ingress: from a container on the ingress's host, the ingress would see the container's Docker
    network as the peer, not the LAN.
- **The server's own API** is published at `--api-domain` (such as `kn.example.com`), proxied to the server's
  listener (`--listen`, loopback by default), so nodes and the CLI reach it over HTTPS. No app may use that domain.
- **TLS modes**, per cluster (`--ingress MODE`), all with HTTP on `--http-port` (80) and HTTPS on `--https-port`
  (443):
  - `acme`: Caddy gets each domain's certificate from Let's Encrypt or ZeroSSL, or from `--acme-ca` with
    `--acme-email`, and redirects HTTP to HTTPS.
  - `internal`: Caddy's own CA issues them, for VPN-only clusters. The server writes the CA's root to
    `STATE/ingress-ca.crt`, for nodes and the CLI to trust with `--ca-cert`.
  - `certs`: certificates obtained elsewhere, such as a DNS-01 wildcard, from `--certs-dir`: `.pem` files each
    holding a certificate chain and its key, readable by Caddy. Caddy never asks a CA. The server reloads Caddy
    when a file in the folder changes, so a renewed certificate is picked up within one interval.
  - `http`: plain HTTP behind another proxy or a Cloudflare tunnel you run. `--trusted-proxy CIDR` (in any mode)
    names the proxies whose `X-Forwarded-For` Caddy believes, read from the right (`trusted_proxies_strict`), so
    the client an app is told of is the address the last trusted proxy saw, not one the client wrote. It has no
    say in which requests a LAN-only app is served (that's the peer).

  A wildcard DNS record and certificate per cluster is the expected setup.

## Images

- **The server runs the registry** (`kn-server`'s `registry`, with `--registry-domain`): a `registry:3` container
  (`--registry-image`) named `--registry-container`, published only on loopback (`--registry-listen`,
  `127.0.0.1:5000`), and served by the ingress at the registry's domain, such as `registry.example.com`. It runs as
  the server's own user, with its storage in the server's state directory:

  ```text
  STATE/registry/config.yml   its configuration, written by the server: deletes allowed, relative URLs
  STATE/registry/secret       the secret it signs upload state with, made once
  STATE/registry/data/        its storage
  ```

  The server keeps it running as configured, checking every 30 seconds, and replaces the container when its image,
  address or configuration changes (a label on the container holds a hash of them).
- **Credentials are checked by the server, in the ingress** (D8). Caddy sends each request for the registry's domain
  to the server first (`GET /registry/auth`, without the body, with the request's `Authorization` and its method and
  path in `X-Forwarded-Method` and `-Uri`), and passes it on to the registry only if the server answers 2xx; a 401
  (with a Basic login challenge, so `docker login` works) or a 403 goes back to the client as it is. The registry
  checks nothing itself, and Caddy removes `Authorization` before passing a request on.
  - **People and CI** log in with an admin or deploy token as the password (any user name):
    `kiwi-nest registry login`, or `docker login registry.example.com`. Either may pull and push any repository;
    only an admin token may delete. A deploy token's name patterns are for apps, not images, since images are
    shared: `blog-deps` serves `blog` and its previews.
  - **Each node has its own credential** (`knr_…`, kept as a hash), which may only pull: given when it joins, and
    replaced every time the node starts, which makes the old one stop working. `node forget` makes it worthless. A
    node runs Docker with a configuration directory of its own, `STATE/docker`, and writes the credential there
    (mode 0600). Logins for other registries can be added to it (`DOCKER_CONFIG=STATE/docker docker login …`) and
    are kept; Compose plugins in the usual directory's `cli-plugins` are still found (`cliPluginsExtraDirs`).
  - The server records every manifest pushed by tag (a `PUT` to `/v2/NAME/manifests/TAG`) for garbage
    collection's grace period, and when the registry was last used, so it doesn't stop it under a pull.
  - A route to the registry's address isn't made for an app's domain, whatever address a node reports, since it
    would skip the check.
- **Docker trusts the ingress's certificate** as it trusts any registry's: with `--ingress acme` or `certs` that's
  usually so; with `--ingress internal`, put the ingress's CA (`STATE/ingress-ca.crt`) at
  `/etc/docker/certs.d/HOST/ca.crt` on every node and every machine that pushes. Docker reaches a registry on
  loopback (`localhost:PORT`, as in the dev cluster and the tests) without checking its certificate, or over plain
  HTTP.
- **`kiwi-nest push LOCAL NAME:TAG`** logs Docker in with the CLI's token, tags LOCAL as `HOST/NAME:TAG`, runs
  `docker push` and prints `HOST/NAME:TAG`, the reference to put in bundles. The host is the registry's domain, with
  the ingress's port if it isn't the default one (`kiwi-nest registry host`).
- **Bundles reference images by that host**, so a bundle works on any node. The server records each app's image
  references when it's deployed.
- **Garbage collection** runs on the server every `--registry-gc-interval` (6 hours) and on `kiwi-nest registry gc`
  (admin; `--dry-run`, `--grace`), since the server knows every app's images on every node.
  1. It lists the registry's tags and their manifests' digests, on loopback.
  2. Tags are grouped by manifest, in each repository, since deleting a manifest deletes every tag that names it. A
     group is kept if any of its tags is used by an app deployed on any node, or being deleted from one, either by
     tag or by the group's digest; or if one was pushed, released (an app using it was redeployed with other images,
     deleted, or its node forgotten) or first seen at that digest within the grace period (`--registry-grace`, 24
     hours). So a tag that shares a manifest with one that's kept is kept too, and a tag pushed some way the server
     didn't see is kept for a grace period after it's first seen. Every other group's manifest is deleted. Nothing
     is deleted while some app's images aren't known (deployed before the server recorded them, with a bundle it
     can't read).
  3. Then, if it deleted anything, or a tag moved to another manifest (leaving the old one untagged), the
     registry's own offline garbage collection frees the layers: the server stops the registry, runs `registry
     garbage-collect --delete-untagged` on its storage in a one-off container, and starts the registry again,
     whatever happened. Meanwhile the check that keeps the registry running leaves it stopped, as the collection
     mustn't run beside it. `--delete-untagged` is left out while an app uses, by digest, a manifest no tag names.
  4. It never stops the registry while something may be pulling: while an online node reports an app deploying or
     starting (or being looked at after its agent restarted), while a deploy is on its way to an online node, or
     within 10 seconds of a request to the registry. It waits for that up to 10 minutes, then leaves freeing the
     layers to its next run. Deploys wait to be saved while it decides what to delete and while the registry is
     stopped (seconds), so no deploy names a tag being deleted, and none reaches a node while the registry is down.

  The gap left: a start that has to pull (an app whose containers were removed) and begins in the moment between
  the check and the stop fails, and the next request tries again after the start cooldown.
- **Nodes prune their own images.** Each node records its apps' images, and when an app stops using one
  (redeployed with others, or deleted) it's released. Every `--prune-interval` (an hour), and on `kiwi-nest node
  prune NODE`, the node removes each released image that none of its apps uses and that was released longer ago
  than `--image-grace` (24 hours). It uses `docker image rm`, which Docker refuses while any container uses the
  image, so a stopped (idle) app's images stay, as do those of anything else on the engine; images its apps never
  used aren't touched. So a delete followed by a deploy within the grace period finds the image on the node (and in
  the registry), and pulls nothing.
- **Versions.** The registry came with version 3 of the agent link (a node's credential, its apps' `starting`, the
  prune command). A node one version behind gets no prune command, which it couldn't read (`node prune` says so),
  has no credential, so it pulls only what its own Docker configuration allows, and doesn't say when an app is
  starting.
- **Mixed architectures:** push multi-arch images, or set `arch` on the bundle. Deploy checks each image the registry
  holds against the node: an index's Linux platforms (attestations aside), or a single image's config. A node of
  another architecture is filtered out like one of the wrong `arch`, so a new nest goes where its images run, and an
  existing nest's node refuses the deploy (`image registry.example.com/app:1 is only built for amd64`). Images
  elsewhere, and any the registry doesn't hold (yet), aren't checked.

## Backups

- **Every backup of app or volume data starts from a read-only snapshot.** The snapshot is instant, so an app pauses
  for milliseconds, not for the length of the upload, whatever the target's format. An app's backup is a **snapshot
  set**: all of its volumes, and its own snapshots of shared volumes (as `@NAME`), taken together while its containers
  are paused (`docker compose pause`, always undone, as for `--from`). A shared volume's is its `data`, taken under
  the volume's lock, so no `volume load` or delete runs meanwhile.
- **Each target picks a format.** Targets are an S3-compatible bucket (R2, S3, …), a directory over SSH, or a
  directory on the machine (such as a mounted share). There can be several, for example daily `send` to R2 and a
  weekly `tar` copy to a NAS. They're configured in one file given to the server (`--backup-targets`), and nodes get
  them, credentials included, from the server (`GET /agent/backup-targets`) for each backup and restore; a
  standalone node takes `--backup-targets` itself. The files a target names (an S3 `secret_key_file`, an SSH
  `identity` and `known_hosts`) are read on the server when it starts, and nodes get what they hold, so the files
  need be only on the server; a node writes an SSH key it's given to a private temporary file for `ssh`. A node
  opens each target on its own: one it can't use fails on its own (in `backup`'s answer, and in the schedule's
  retries), and the others still work.

  ```yaml
  targets:
    - name: r2
      s3: { endpoint: "https://ACCOUNT.r2.cloudflarestorage.com", bucket: backups, access_key: …, secret_key_file: /etc/kiwi-nest/r2-secret }
      prefix: home/            # several clusters can share a bucket
      every: 24h               # scheduled; without it, only `kiwi-nest backup`
      full_every: 7d           # send only: a full backup when the chain's full one is older
      keep: { last: 3, daily: 7, weekly: 4, monthly: 6 }
    - name: nas
      ssh: { host: backup@nas.lan, path: /srv/kiwi-nest, identity: /etc/kiwi-nest/backup-key }
      format: tar
      every: 7d
  ```

  - **`send` (the default)** uploads a `btrfs send` stream compressed with zstd: one stream per volume, one after
    another in one object, which plain `btrfs receive` also reads. Backups are incremental against the previous
    backup's snapshot set, kept on the node, with a full backup weekly. Fast and small, and a restore keeps
    snapshots sharing space. Restoring needs btrfs, and sending needs root (the kernel's rule).
  - **`tar`** uploads a full archive of the snapshot set every time, compressed with zstd, one top-level directory
    per volume, keeping numeric owners, modes (setuid and the like included), timestamps (to the nanosecond, in PAX
    records), symlinks, hard links, device nodes, FIFOs and extended attributes (`SCHILY.xattr`); sockets are
    skipped. It restores anywhere, even without kiwi-nest (`tar --zstd -xpf`, adding `--xattrs` for the
    attributes), but it's larger and slower, and a restore keeps no sharing.
- **A backup's key says what it is**, so a target's listing is the whole record: nothing about backups is kept in
  the server's database, and a restored server, or another cluster, sees the same chains.

  ```text
  PREFIX/apps/APP/STAMP.full.send.zst           a full send backup of APP (STAMP: 20261106T030000Z, UTC)
  PREFIX/apps/APP/STAMP.after-PARENT.send.zst   an incremental one, against the backup taken at PARENT
  PREFIX/apps/APP/STAMP.tar.zst                 a tar backup
  PREFIX/volumes/NAME/…                         the same for shared volumes
  PREFIX/server/STAMP.tar.zst                   the server's own state
  ```

  A new backup's stamp is after every one of its app's or volume's in its targets, so keys never collide.
- **Chains.** The node keeps snapshot sets in `VOLUMES/backups/apps/APP/STAMP` (and `…/volumes/NAME/STAMP`). A
  `send` backup to a target continues a chain only from the newest set that's both still on the node and in the
  target, with every backup its chain needs; and only if that chain's full backup is younger than the target's
  `full_every` (and `--full` wasn't given). Otherwise it's a full backup. A volume new since the parent is sent
  whole within an incremental backup. After each backup, the node keeps only the sets some `send` target could
  continue from (each one's newest), so a set no target took, such as one whose upload failed, is destroyed and
  never becomes a parent. Backups of one app or volume never overlap. Deleting an app or a shared volume sets its
  sets aside at once (`VOLUMES/backups/apps/.gone-…`, destroyed by later backups and the next start), so a new one
  of the same name starts its own chains; an app's `--keep-data` keeps them. A forgotten node sets `VOLUMES/backups` aside with the rest.
- **A failed upload never leaves a backup that looks complete.** Uploads are fed through a channel that ends with
  an explicit end marker; a producer that fails (or panics, or a node that stops) never sends it. An S3 upload is a
  single `PUT` when it fits in one part (16 MiB, growing for large ones), and otherwise a multipart upload,
  completed only after the end marker and aborted on any failure. (Parts left by a crash stay invisible until a
  bucket lifecycle rule aborts them; give the bucket one.) A directory or SSH upload writes `.partial-NAME` beside
  the final name, checks its size, syncs it and renames it into place; listings never show partial files. Over SSH,
  a failed upload is killed rather than ended, so the other side never sees a clean end of data.
- **Restores work on any node**, and the key's suffix (`.send.zst` or `.tar.zst`) says which format it is.
  `deploy NAME ./bundle --restore KEY --node B` brings an app back on another node after its node is lost;
  `volume create NAME --restore KEY` does the same for a shared volume. `--target` names the target; by default it's
  the first that has the key. The server checks that the key and its whole chain are in the target before it saves
  anything, and a deploy token may restore another app's backup only where it may use that app as `--from`.
  - Only an app's first deploy restores, like `--from` (which it can't be combined with); later deploys say it was
    ignored. The restored volumes are made in the first deploy's staging directory and moved into place with the
    rest, so a failed restore leaves nothing. Volumes the bundle declares but the backup lacks start empty; what
    the backup holds that the bundle doesn't use is dropped, with a note. An app's snapshot of a shared volume
    comes back as its snapshot again if the bundle mounts that volume in `snapshot` mode. It's staged beside its
    place, and recorded as pending in the app's record before anything is moved into place, so a deploy that fails
    (or a node that stops) after that moves it into place when tried again, and the sweep keeps it; a pending one
    that's gone is refused, never replaced by a fresh snapshot of the shared volume's current data.
  - Writes and clones only ever open regular files (checked before and after opening, without blocking), so a
    backup that makes a device node or a FIFO can't write to a disk of the host's or hang the restore.
  - A `send` chain is received in order, full backup first: each backup's subvolumes are snapshots of the
    previous one's with its changes applied, and the previous ones are then destroyed. Receiving is kiwi-nest's
    own (see D23): each command becomes a file operation in the new subvolume, with every path confined to it
    (opened one component at a time without following symlinks, and acted on with `*at` calls that don't follow
    the last one), so a damaged or hostile backup can't write outside it. Each command's CRC is checked.
  - A tar archive is extracted into a fresh subvolume per top-level directory, by the same confined operations.
  - Without root (tests, a development node), files' owners can't be restored to other users, so that's skipped.
- **Retention** is per target: the newest `last`, and the newest of each of the last `daily` days, `weekly` weeks
  (from Monday) and `monthly` months that have a backup; with none of them set, everything is kept. It never deletes
  a backup that a kept incremental one needs (its whole chain is kept), nor the newest. It runs after each backup,
  for that app, volume or the server. It never deletes a backup taken before the app or volume was created: those
  are an earlier one's of the same name (deleted, or lost with its node), so a new app can't push them out.
  Backups of deleted apps stay until deleted by hand.
- **The schedule.** Every minute (`--backup-check`), the server lists each target that has `every`, and backs up
  whatever's due there (its newest backup in that target is older than `every`): every app on an online node (apps
  whose bundle says `x-kiwi-nest.backups: false`, such as previews, are skipped; `kiwi-nest backup app` still works)
  and shared volume, with one command per app or volume naming the due targets, and the server itself. A backup
  that fails is tried again after a while (the smaller of `every` and 15 minutes).
- **Commands.** `kiwi-nest backup app|volume NAME [--target T] [--full]` and `backup server` back up now, and wait;
  `backup list [app|volume|server] [NAME]` lists what the targets hold (deploy tokens see only their apps').
- **Versions.** Backups came with version 2 of the agent link, and nodes report the version they speak in their
  facts. A node from before (one version behind) gets no backup command, which it couldn't read, and no restore,
  which it would ignore, deploying the app empty: both are refused with a reason, and the schedule skips it.
- **The server's own state** (its SQLite database and bundles) is backed up to the same targets, always as tar,
  since the server's host may not have btrfs, and so there's no snapshot to start from. A tar of the live database
  file and its WAL could capture a torn or partial database. Instead:
  - Bundle deletion is held off (deletes that come up meanwhile leave their files, to be swept afterwards).
  - The server takes a consistent copy of the database with SQLite's online backup API (rusqlite's `backup`
    feature) into a staging directory beside the bundles, in one step: one read transaction, which in WAL mode
    never blocks the server's writes. The copy is checked with `PRAGMA integrity_check`.
  - It hard-links every bundle the copy refers to into the staging directory, resumes bundle deletion, and sweeps
    what was held back. Bundles are written once, named by their digest, and never changed, so a link is a copy.
  - It tars the staging directory (`server.sqlite` and `bundles/`) to each target; only this takes long, and
    nothing waits on it.

  A bundle deleted between the copy and the links (an app deleted, or a redeploy's cleanup) would leave the backup
  naming a bundle it doesn't hold; holding deletion off over that window, rather than taking the lock for the whole
  backup, closes the race without making deletes wait for an upload (see D25). `kiwi-nest server restore KEY
  --state-dir DIR --backup-targets FILE` puts the database and bundles into an empty state directory, checking the
  database first; the server then starts on it as usual, and nodes, whose tokens are in it, reconnect. A node that
  applied generations beyond the restored database's moves the server's up to them (see Server and nodes).

## Web UI

- **What it is.** A React and TypeScript app (`web/`, built with Vite), built into `web/dist` by `make web` and
  embedded in the server with `rust-embed` (`kn-server`'s `ui`; a server built without it serves a page saying so).
  The server serves it at `/` on its own listener, so on `--api-domain` through the ingress, and it uses the same API
  as the CLI: nothing in it is the UI's own but logging in. Routing is in the URL's fragment (`#/apps/blog`), so the
  server only serves `index.html` and the files Vite names by their contents (cached for good). Every page has a
  strict Content-Security-Policy (only the server's own scripts, styles and API; no inline scripts, no framing).
- **Views.** Nodes: online or not, cordoned, version and link version, architecture, memory and headroom, labels,
  the btrfs filesystem's free and unallocated space (with a warning below 10%), the space its volumes take, and
  its nests. Nests: their node, apps, shared volumes, memory and disk use, and why they're where they are. Apps by
  node: status, containers, domain, nest, idle timeout and last activity, and each app's details: its containers,
  placement, volumes with their space, and its recent commands (`GET /apps/{name}/commands`: what was run, by whom,
  and how it ended; inspecting isn't listed). Shared volumes with their snapshots and the space each takes, and
  every app's volumes. Backups by target. The lists refresh every few seconds; an app's details from its node every
  30 seconds, since each is a command; the backups only when asked, since listing reads the targets. Nothing
  refreshes while the tab is hidden, and everything does when it's shown again.
- **Actions:** suspend, resume (which wakes a suspended or idle app and returns once it's up), logs (followed as
  they come), back up now, cordon and uncordon. Deploying and deleting stay with the CLI and CI.
- **Users and logins.** The UI's users are made with an admin token (`kiwi-nest user add NAME`, which asks for the
  password; `user list|passwd|github|delete`), and each may do what an admin token may. Passwords (at least 10 characters)
  are kept as Argon2id hashes. Logging in (`POST /session`) gives a session: a random token in a cookie
  (`__Host-kn-session`) that's `HttpOnly`, `Secure`, `SameSite=Strict` and, through the `__Host-` prefix, host-only,
  so no script can read it and no app on a sibling domain can set one. The server keeps the token's hash. A session
  ends after 12 hours unused, after 7 days in any case, on logging out, and when the user's password or linked
  GitHub account changes or the user is deleted. After five failed logins for a name, the next is refused for a second, doubling with each failure
  up to 15 minutes; a name that doesn't exist takes as long to refuse. At most four passwords are checked at once,
  since each check takes memory on purpose. The lockout is by name alone, on purpose: a limit by client (its address,
  from the ingress's `X-Forwarded-For`) would let anyone with many addresses keep guessing at a password. The price is
  that whoever can reach the login and knows a user's name can keep that user locked out of the UI, 15 minutes at a
  time. Tokens aren't affected, so the CLI still works, and the clusters
  this is for put few people at the login page; a client limit in front of it belongs to the ingress if it's ever
  needed.
- **Logging in with GitHub** (`--github-client-id`, `--github-client-secret-file`; `kn-server`'s `github`) is another
  way to the same session, for users an admin linked to their GitHub account (`kiwi-nest user github NAME LOGIN`,
  `--unlink`). Logging in never makes a user, so an account nobody linked gets nowhere, and the password stays for when
  GitHub is down. It's GitHub's web flow through an OAuth app of the cluster's owner: `GET /session/github` sends the
  browser there with a random state and a PKCE challenge, and `/session/github/callback` redeems the code from the
  server, asks whose token it got, and drops the token (it has no scopes). The state and the verifier stay in the
  browser meanwhile, in a 10-minute `__Host-` cookie that's `SameSite=Lax` (GitHub's page sends the browser back, so
  `Strict` wouldn't come along), so only the browser that started a login can finish it, and the server keeps nothing
  about unfinished ones. Accounts are matched by GitHub's numeric ID, looked up when they're linked, not by a login
  that can be renamed and taken by someone else. Linking another account, or none, ends the user's sessions. Logging
  out ends the session here, not at GitHub. The browser makes every hop but two from the server to GitHub, so an API
  that's only for the LAN works.
- **Cross-site requests are refused.** The apps' domains are siblings of the server's (`blog.example.com`,
  `kn.example.com`), which browsers count as the same *site*, so `SameSite=Strict` alone would still let an app's
  page (a pull request's preview, say) send requests with the cookie. So a request carrying it is refused unless
  it's from the server's own pages: `Sec-Fetch-Site` must be `same-origin` (or `none`, for an address typed in),
  and `Origin`, when sent, must match the request's `Host`. A request that changes anything must also say so
  positively (`Sec-Fetch-Site: same-origin`, or a matching `Origin`) and be JSON (`Content-Type:
  application/json`, the UI sending `{}` when there's nothing to say): no form or plain request from another page
  can be, and anything else needs a CORS preflight, which the server never grants. Logging in is checked the same
  way, so another site can't log a browser in as someone else either. A request with a token in `Authorization`
  is judged by its token alone; browsers never add one by themselves.

## Install and upgrades

The how-to is [install.md](install.md). Every command here runs as root on the machine it sets up.

- **Releases** are published on GitHub for a tag `vVERSION` (`.github/workflows/release.yml`): static binaries for
  `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl` (server, node and CLI), the CLI alone for macOS
  (`aarch64-apple-darwin`, `x86_64-apple-darwin`; the binary without its `cluster` feature), each named
  `kiwi-nest-VERSION-TARGET`, and `SHA256SUMS` listing them. `make release` writes the same files into `dist/`, which
  `kiwi-nest upgrade --from DIR` takes in GitHub's place.
- **Installed releases sit side by side** (`kn-install`'s `layout`, D28):

  ```text
  /usr/local/lib/kiwi-nest/releases/VERSION/kiwi-nest   each release's binary; old ones are kept for rollbacks
  /usr/local/lib/kiwi-nest/releases/VERSION/dist/       on the server's host: the release's Linux files and SHA256SUMS
  /usr/local/lib/kiwi-nest/current -> releases/VERSION  the one in use, swapped by one rename
  /usr/local/bin/kiwi-nest -> /usr/local/lib/kiwi-nest/current/kiwi-nest
  ```

  A release is written beside its place, checked, synced and renamed in; before it's made current, it's run
  (`kiwi-nest version`) and must say it's that version, which catches a file for another architecture or a damaged
  one. A process knows it runs from an installed release by its own path (`/proc/self/exe`).
- **systemd units, and each host's drop-in** (D29). `kiwi-nest-server.service` (as the unprivileged `kiwi-nest`
  user, D9), `kiwi-nest-caddy.service` (as `kiwi-nest-caddy`, with only `CAP_NET_BIND_SERVICE`) and
  `kiwi-nest-node.service` (as root, after Docker) are the same on every host and run
  `/usr/local/bin/kiwi-nest ROLE $KIWI_NEST_ARGS`. A host's own flags are in `UNIT.d/host.conf`, which sets
  `KIWI_NEST_ARGS` (and for a node `RequiresMountsFor=` its volumes, so it starts after their mount). `server init`
  and `node join` write the drop-in; upgrades write the units again from the new release (`kiwi-nest units`, run
  with the new binary) and never touch a drop-in.
- **`kiwi-nest server init`** checks the machine (ports 80 and 443, Caddy's admin address, Docker for the registry) and the server's flags
  (as the server parses and checks them), installs itself, makes the two users and the state directory, installs
  Caddy (a pinned release, checked against the SHA-512 recorded in `kn-install`'s `caddy`, not only against the
  checksums file beside it; a distribution's package would start a Caddy of its own on port 80), whose boot
  configuration (`/etc/kiwi-nest/caddy.json`) is its admin API on loopback alone (`--caddy-admin`, which also goes
  in the server's drop-in; a later run without it keeps the drop-in's), writes the units and the drop-in, makes the
  first admin token itself (`kn_server::first_admin_token`, so it's printed to whoever ran the command rather than
  to the journal) and prints it at once, then starts everything: a unit that fails to start doesn't lose the token,
  which a second run wouldn't make again. `kiwi-nest units` (so `upgrade` and `rollback` too) writes Caddy's boot
  configuration again from the drop-in's `--caddy-admin`. With `--ingress internal` it waits for the CA's root and says how to trust it.
- **`kiwi-nest node join URL --token JOIN`** checks, reporting every problem at once: Docker and the Compose plugin;
  the volumes directory, on btrfs, reached without symlinks, and (a warning) mounted from `/etc/fstab`; the private
  address (`--address`, by default the source address of the route to the server), which must be this machine's,
  private (RFC 1918, shared address space as Tailscale uses, IPv6 unique local) unless `--allow-public-address`,
  and free to listen on; and that the server answers, at a version no older than the node's. It joins
  (`kn_node::agent::join`: the node's tokens go in `agent.json` and its registry credential in its Docker
  configuration, as on a first start), so a bad token fails before anything is installed, installs itself, copies `--ca-cert` for the node and, with a registry, for Docker
  (`/etc/docker/certs.d/HOST/ca.crt`), writes the unit and its drop-in, starts it, and says how to firewall the
  gateway's port to the server's host.
- **`kiwi-nest upgrade`** on the server's host fetches the release (GitHub's latest, `--version`, or `--from DIR`)
  for every Linux target the release has into its `dist/` (this machine's must be there; a missing one only means
  the server can't offer it to nodes of that architecture, and it says so), each file checked against `SHA256SUMS`
  before it's put in place, installs this machine's, copies the database with SQLite's backup API (to `STATE/upgrades/`, in case the new release's
  migrations need undoing), makes it current, writes the units, restarts the server, waits for it to answer with
  the new version, and keeps the newest three releases (`--keep`). With an admin token it then follows the rollout,
  running the new release's `upgrade status --wait`, since the upgraded server refuses the older CLI it was started
  as. On a node's host, it restarts the node instead.
- **The server upgrades the nodes, one at a time** (`kn-server`'s `upgrades`, D30). It offers its release for each
  architecture it has: the files in its release's `dist/`, checked against their `SHA256SUMS` when it starts, then
  its own binary for its own architecture. Whenever no node is being upgraded, the first node by name that's online,
  older than the server, speaks version 4 of the agent link or later and runs from an installed release
  (`NodeFacts::self_upgrade`) gets `Upgrade { version, sha256, size }`. The node downloads its architecture's file
  (`GET /agent/releases/{version}/{arch}`) into its own releases, checks its size and SHA-256 and that it runs, and
  answers; then it waits for the changes and commands it's applying (taking the lock forgetting takes), starts
  nothing more, makes the release current, stops its gateways and executes the new binary in its own place, with
  the same arguments (D28). Its apps keep running, and the new agent adopts them, as after any restart: only the
  gateway is down, for that moment. Once it polls again reporting the server's version, the next node's turn comes.
  A node that refuses the release, or doesn't come back running it within three minutes
  (`upgrade_restart_timeout`), fails, and that **halts the rollout**, so a bad release stops at one node.
  `GET /upgrade` (`kiwi-nest upgrade status`) shows each node's state (`current`, `pending`, `upgrading`, `failed`,
  or `manual` with why: from before upgrades, not installed, or no release for its architecture), and `POST
  /upgrade` (`kiwi-nest upgrade nodes`) carries on after a failure; so does a server restart. The server only ever
  upgrades: a node newer than it keeps its release.
- **Versions.** The server keeps serving nodes one agent-link version behind it (and older, to
  `OLDEST_PROTOCOL`), so a cluster mid-rollout works as usual. Upgrades came with version 4: an older node gets no
  `Upgrade` command and is upgraded by hand. **The CLI must be at least as new as the server**: it sends its version
  in its `User-Agent` (`kiwi-nest/VERSION`), and the server answers an older one `426 Upgrade Required`, saying which
  version to install, on every route but `/version` (D31). Other clients (browsers, curl, Docker) aren't checked.
- **`kiwi-nest rollback [VERSION]`** makes an older installed release current again (the previous one by default),
  writes its units, and restarts what the machine runs. A server whose database a newer release migrated refuses
  it; the copy `upgrade` made is the way back, by hand.
- **The GitHub Action** (`action.yml`, running `scripts/action.sh`) installs the CLI of the server's version (asked
  at `/version`, so it's never older; or `version:`), checked against the release's `SHA256SUMS`, then on a pull
  request deploys `APP-prNUMBER` `--from` production, so it's in production's nest and starts from a snapshot of
  its data, with `--domain` (the input, with `{name}` and `{number}`), `--idle-timeout 10m`, `--no-backups` and
  `--access` if the `access` input is set; when
  the pull request closes it deletes the preview, and one that was never deployed isn't an error. Its token is a
  deploy token for the previews' pattern with production as `--from`, so it can't change production. The deploy
  flags rewrite the bundle's `x-kiwi-nest` as the CLI packs it (`kn-bundle`'s `overrides`, D32), so the server and
  the node check an ordinary bundle.

## Failure and recovery

Nothing fails over. A node that goes away takes its nests down: the server shows it offline, and its apps as
unreachable. If the server's host is down, every app is unreachable, even though the apps keep running on their nodes.

To bring a lost node's apps back on another node:

1. **Make sure the old node is really gone**: powered off, or with its apps stopped. While a node runs cut off from
   the server, its always-on apps keep running. HTTP traffic no longer reaches them once their routes move, but their
   background work does.
2. **`kiwi-nest node forget NODE`** says what it will release, asks for the node's name to confirm (or `--yes`),
   and reminds you of step 1. It then revokes the node's token, keeping it as a tombstone (see [Server and
   nodes](#server-and-nodes)), and releases what was placed on the node, all in one transaction: its apps' names and
   domains, its shared volumes and so its nests, which can be placed again elsewhere. A change still being followed
   for the node ends, saying the node was forgotten, and its open commands are lost. It refuses while the node is
   online, unless given `--force` (the node then hears at once, through its open poll).
3. **Restore the nest elsewhere**: each shared volume with `volume create NAME --restore KEY --node B`, then each app
   with `deploy NAME ./bundle --restore KEY` (it joins its volumes' nest; `--node B` for one on its own), then
   previews again `--from` their production app. `backup list` shows the keys; the newest is usually the one.

**A forgotten node that comes back never runs its apps again**, so an app can't run twice, with one copy on stale
data:

- The server answers the node's next request with `410 Gone` and a body saying `node forgotten`, with the node's ID
  and name. The node only takes that exact answer, for its own ID, as being forgotten: network errors, `401`s
  (a wrong token; a token never issued gets an ordinary `401`), a proxy's `410` and every other error just mean it
  tries again later.
- On that answer, the agent stops applying anything and waits for what's in flight to finish. It records in
  `agent.json` that it was forgotten, and drops its token. It then closes its apps (every new operation is refused,
  starts for requests included, and its routes are removed), and runs `docker compose down` for every app, so no
  container is left for Docker to restart.
- Only the apps recorded in `STATE/state.json` are taken down. A node records an app's Compose project there before
  its first `up` and keeps the record until a `down` succeeds, so a project that isn't recorded wasn't started by
  the node, and its name can't say whose it is: on a shared Docker Engine, prefix `kn-` matches node `kn-dev-a-`'s
  apps too (`kn-dev-a-blog` is `kn-` and app `dev-a-blog`). Such projects are left running, and named in a warning
  in the node's log.
- It then moves its data aside by renames within the filesystem, so nothing is copied or deleted:

  ```text
  VOLUMES/forgotten/TIMESTAMP/apps/            was VOLUMES/apps
  VOLUMES/forgotten/TIMESTAMP/shared/          was VOLUMES/shared
  VOLUMES/forgotten/TIMESTAMP/state.json       was STATE/state.json, with every subvolume's ID
  VOLUMES/forgotten/TIMESTAMP/bundles/         was STATE/apps (bundles and generated Compose files)
  VOLUMES/forgotten/TIMESTAMP/forgotten.json   which node it was, and when it was forgotten
  ```

  If the state directory is on another filesystem, `STATE/apps` goes to `STATE/forgotten/TIMESTAMP/apps` instead,
  and `state.json` (a few kilobytes) is copied and then removed (a copy found already in place, the same as the
  original, means only the removing is left to do).
- It records that all that is done, and the node exits with why. It refuses to start again until it's given a
  fresh join token (`--join-token`), which makes it a new node with a new identity and an empty desired state; it
  may take its old name. The server never re-attaches a forgotten node's old records.
- Every step can be run again. A node cut off part way finishes the job when it next starts, before it opens its
  apps, so it never adopts (and starts) an app it should have taken down. `node --standalone` does the same with
  a forgotten node's state directory, and then refuses it.
- The data set aside is deleted only by hand.

The one gap left is the time a forgotten node spends running while it can't reach the server, which is why step 1
comes first. That includes a reboot before the node has heard: Docker's restart policies start its always-on apps'
containers again as the machine comes up, and the node adopts them as it starts, so they run for a moment (at least
until its first poll is answered) before it hears it was forgotten and takes them down.

## Code layout

One Cargo workspace. A few crates keep the server and node apart and build in parallel; modules divide them further.

| Crate | Modules | What it does |
| --- | --- | --- |
| `kiwi-nest` (bin) | `cluster`, `install` | The one binary; `clap` chooses between `server`, `node`, `upgrade`, `rollback` and the CLI commands. `cluster` runs the server and the node; `install` is `server init`, `node join`, `upgrade` and `rollback`. Both are behind the `cluster` feature (on by default); without it the binary is the CLI alone, as built for macOS. |
| `kn-install` | `layout`, `checksums`, `release`, `systemd`, `checks`, `caddy` | Installing on a machine: releases side by side and the current one, `SHA256SUMS`, fetching releases (GitHub, or a directory), the systemd units and drop-ins, the checks a machine must pass, and the pinned Caddy. |
| `kn-proto` | `api`, `agent`, `state` | Types shared by the CLI, server and nodes: API requests and responses, the agent link's polls, desired state, reports and commands. Versioned, so the server can talk to nodes one version behind. |
| `kn-bundle` | `zip`, `compose`, `manifest`, `generate`, `overrides` | Safe ZIP reading, validation of the Compose subset and `x-kiwi-nest`, and the generated Compose file. No I/O beyond the bundle, so plain unit tests cover it. |
| `kn-btrfs` | | btrfs ioctls (create, snapshot, destroy, read-only snapshots, send), subvolume checks, paths opened without following symlinks, and measuring a subvolume's space (`usage`, from its files' extents). |
| `kn-node` | `volumes`, `runtime`, `apps`, `gateway`, `agent` | The node: the volume layout and rules; `docker compose` through `tokio::process`; each app's lifecycle (one task per app, so its operations are serialized), the state file, and measuring the volumes' space (`apps/usage`); the `hyper` gateway; the link to the server (joining, the poll loop, the per-app applier, commands). |
| `kn-server` | `api`, `agent`, `store`, `scheduler`, `bundles`, `backups`, `auth`, `hub`, `ingress`, `registry`, `ui`, `upgrades` | The server: `axum` APIs for the CLI (`api`) and for agents (`agent`), SQLite (`store`, with `nests` among its tables), placing new nests (`scheduler`), the bundle store, backup targets, the schedule and its own backups (`backups`), tokens, what's only in memory (`hub`: online nodes, waking polls, callers waiting on commands), Caddy sync, the registry, and the embedded UI with its users' logins and sessions (`ui`, and `store`'s `users`). |
| `kn-backup` | `key`, `target`, `store`, `s3`, `ssh`, `sendstream`, `receive`, `fsops`, `tarball` | Keys, chains, choosing a parent and retention; targets and their stores (S3, SSH, a directory), uploads and downloads through zstd that never leave a failed upload looking complete; the send stream format and receiving it as confined file operations; tar archives and extracting them. Used by nodes, and by the server for its own state. |
| `kn-cli` | | The CLI: clusters in `~/.config/kiwi-nest`, and the commands. |
| `web/` | | The web UI (React, TypeScript and Vite), built by `make web` into `web/dist` and embedded in `kn-server` with `rust-embed`. |

Main dependencies: `tokio`; `hyper` 1 and `hyper-util` (the gateway, WebSocket upgrades included); `axum`; `reqwest`
with rustls and its `ring` provider (no OpenSSL, and nothing that needs CMake to cross-build); `rusqlite` (bundled); `serde`, `serde_json` and a maintained YAML crate; `zip`, `zstd`,
`tar`; `libc` (the btrfs ioctls); `clap`; `tracing`; `rusty-s3` (a small S3 signer rather than the AWS SDK). Releases are static binaries
for `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl`, built with `cargo zigbuild`; the CLI is also built
for macOS.

## Decisions

| # | Decision | Why, and what was rejected |
| --- | --- | --- |
| D1 | Rust, one static musl binary per architecture. | Installing is copying one file. Go was the alternative; TypeScript would need a runtime on every node and has no direct ioctls. |
| D2 | Apps are Compose bundles with `x-kiwi-nest`, restricted to a safe subset. Code in the bundle, dependencies in images. | Image-only apps would need an image build per PR; a custom manifest would reinvent Compose. |
| D3 | Every app volume is a btrfs subvolume; Docker named volumes aren't used. | Previews snapshot production instantly, backups are `btrfs send`, and a move is send and receive. Named volumes can only be copied byte by byte. |
| D4 | The nest is the unit of colocation, worked out from `--from` and shared volumes, plus an explicit `nest:`. | General affinity rules are more than single apps need. |
| D5 | Nodes long-poll the server: desired state with generations for what's deployed, commands for one-off actions. | Stays correct across disconnects without storing, re-sending and de-duplicating every command. Pushing over SSH needs keys on every node and breaks behind NAT. |
| D6 | One ingress Caddy per cluster, proxying to node gateways over the private network. | Wildcard DNS and certificates just work, and moving an app needs no DNS change. A Caddy per node would need DNS-provider code, certificates on every node and a DNS change on every move. Cost: a private network, and the ingress is a single point of failure (accepted, since there's no HA). |
| D7 | Server storage is SQLite through `rusqlite` (bundled), on a dedicated blocking thread, with numbered migrations. | Transactions for reserving names, domains and nests. JSON files would need a global lock; `sqlx` adds build-time database setup for little gain. |
| D8 | One registry per cluster, behind the ingress, which has the server check every request's credentials first (Caddy's forward auth); nodes get pull-only credentials of their own. | A registry per node would mean knowing the node before pushing, and pushing again on every move. The registry's own token auth was the alternative: it needs a token service and a signing key, and a revoked token keeps working until the tokens issued for it expire. Checking in the ingress uses the tokens the server already has, takes effect at once, and lets the server see every push, which garbage collection's grace period needs. Cost: a round trip to the server on loopback for every request, and a registry that checks nothing itself, so it's published only on loopback. |
| D9 | The node agent runs as root under systemd; the server runs as its own unprivileged user. | Controlling Docker is already root-equivalent, and root keeps btrfs and file ownership simple. |
| D10 | No failover; recover by restoring from backup with `--node`. | Without replicated data, automatic rescheduling would bring an app back empty, which is worse than down. |
| D11 | Each backup target chooses `send` (default) or `tar`; the server's own state always uses tar. | Only `send` couldn't be read without btrfs; only tar is slower, larger and loses sharing. Incremental tar isn't worth its complexity for occasional off-site copies. |
| D12 | Bundles can't use Compose variable interpolation; Compose runs with an empty environment and no `.env`. | The node's environment (tokens, paths) never reaches an app, and a bundle behaves the same on every node. Interpolating from the node's environment leaks it; interpolating from a `.env` in the bundle adds a second way to say what `env_file` already says. |
| D13 | Every subvolume's ID is recorded when it's put in place and checked before every start; a missing or different one is refused, never recreated. | Previews and shared volumes make it easy to mount the wrong data: a swapped directory could give a preview production's live database, or give production an empty one. Checking only that the path is some subvolume wouldn't catch a swap of one for another. |
| D14 | The gateway only reads each app's gate and asks for starts; starts, idle stops, suspends and deploys all run in the app's own task. | Nothing overlaps (a stop can't race a start or a deploy), and a start belongs to no request, so a client that goes away can't cancel it. A start owned by the first request would need hand-offs when that request is cancelled. |
| D15 | The starting page polls its own URL with a `Kiwi-Nest-Status` header, and reloads only on `ready`. | A reserved path would take a URL away from every app; a header doesn't. Reloading only on success means a failed start shows its error once rather than reloading into another start. |
| D16 | Desired-state entries are each app's latest state, stamped with a per-node sequence number; nodes record every change they finish by generation. | Polls are then "what changed after N", a restarted node asks from 0, and repeats are harmless: nothing is queued per node, and a change cut off by a crash simply runs again. A log of steps would have to be stored, re-sent and de-duplicated, and replayed in full after an outage. |
| D17 | Commands are handed out at most once, and a delivered command missing from the node's next report has failed. | A one-off action (resume, logs) that runs twice or late is worse than one that fails and is retried by a person. Re-sending would need idempotency keys on every action. |
| D18 | A change is saved and answered at once; the CLI follows it on a route of its own until the node reports it. | Holding the deploy's request open would tie the result to one connection: a server restart or a proxy timeout would lose it, though the change is saved. Following it can resume. |
| D19 | Nests are known by name and exist while they have members; an app with nothing else naming its nest is in the one named after it. | Named nests let an app join another's (`nest: shop`) without inventing IDs, and a nest that dissolves when emptied can be placed afresh rather than pinning a name to a node for ever. An explicit nest object, made and deleted by hand, would be one more thing to manage for every app. |
| D20 | `node forget` keeps the node and its token as a tombstone, and a forgotten node acts only on an exact `410 node forgotten` for its own ID. | Deleting them would make a returning node indistinguishable from a wrong token, so it couldn't be told to stand down. Acting on anything looser (a `401`, a network error, a proxy's `410`) would let an outage or a misconfiguration take a working node's apps down. |
| D21 | Each node has its own ingress token, which the ingress adds as a header and the gateway's ingress listener requires (403 otherwise) and removes; forwarding headers are believed only alongside it. | The gateway can't tell the ingress from another machine on the private network by address alone, and basic auth is checked only at the ingress. A token per node limits what one leaked token opens. TLS client certificates between Caddy and the gateways would also work, but need a CA and rotation for little more on a firewalled LAN. |
| D22 | The server owns Caddy's whole configuration, keeps it only in Caddy's memory, and on every change and every interval reads it back and loads its own only if it differs. | Caddy restarting with nothing is then the same as any other drift, fixed within one interval, and an unchanged configuration never reloads Caddy (which would close WebSockets). Patching parts of Caddy's configuration would need the server to track what Caddy has; letting Caddy persist it would write the ingress tokens to disk. |
| D23 | kiwi-nest receives `send` streams itself, applying each command as a file operation confined to the new subvolume; sending is the kernel's ioctl. | No `btrfs-progs` on nodes (as for the other ioctls), and a backup from outside the node can't write outside its subvolume: every path is checked and opened without following symlinks. `btrfs receive` would need the binary, `chroot`s rather than checks, and marks received subvolumes for a search kiwi-nest doesn't need, since it knows the chain it's receiving. The objects stay readable by plain `btrfs receive`. |
| D24 | A backup's key carries what it is, its time and its parent; the target's listing is the only record of backups. | A key alone is enough to restore from, chains and retention need only a listing, and nothing can disagree with the target: a restored server, a new cluster or a person with the bucket sees the same thing. A catalog in the database would go stale with every manual change to the bucket and be lost with the server. |
| D25 | The server's own backup holds bundle deletion off from just before its database copy until the bundles it names are hard-linked, then sweeps what was held back. | The backup can't name a bundle it lacks, and deletes never wait: they're only deferred, for milliseconds. Locking deletion for the whole backup would hold it up for the upload's length; linking without the hold would still race a delete in the moment between the copy and the link. |
| D26 | The web UI's users log in with a password, and a session cookie stands for an admin on the CLI's own API, but only on requests from the server's own pages (`Sec-Fetch-Site` and `Origin`), and only JSON for changes. | The UI needs no API of its own, and a browser never holds a token a script could read. `SameSite` alone isn't enough, since apps on sibling domains count as the same site, and a preview runs whoever's pull request it is. Tokens pasted into the UI would sit in the page's storage, readable by any script that got in; a separate UI API would double what has to be kept right. |
| D27 | Nodes measure their subvolumes' space from their files' extents (`FIEMAP`), now and then, counting extents shared within each group of subvolumes that can share data once. | No quota groups, which slow btrfs down, must be enabled per filesystem, and have had their own bugs; the extents say both what a subvolume holds and what it shares, as `btrfs filesystem du` shows. Grouping by what can share (an app, its previews, its shared volumes and their snapshots) gives each nest's disk use without listing every extent to the server. Measuring on each request would read every file's metadata far too often. |
| D28 | Releases are installed side by side, the current one is a link swapped by one rename, and a node upgrades by executing the new release in its own place. | Old releases stay for a rollback, and the link is always one whole release or the other. Executing in place needs nothing from systemd (it works in the dev cluster too) and keeps the process, so the unit never sees a stop; apps keep running either way, since the agent adopts them. Replacing the binary file itself would leave nothing to go back to; exiting for systemd to restart the unit would tie upgrades to `Restart=` and its rate limits. |
| D29 | Units are the same on every host and run `kiwi-nest ROLE $KIWI_NEST_ARGS`; a host's flags are in a drop-in that upgrades never touch. | Upgrades can then write the units from the new release without losing anything a host set, and a person can see and change a host's flags in one file. Environment variables for each flag would need every flag to have one; a configuration file of kiwi-nest's own would be a second way to say what the flags say. |
| D30 | The server rolls its release out one node at a time, waits for each to come back running it, and halts at the first failure. | A release that breaks on a node breaks one node, not the cluster, and each node's gateway restart is on its own. Upgrading every node at once would be faster but would take every app's gateway down together and spread a bad release everywhere; an admin pushing to each node would need SSH to every node. |
| D31 | The CLI sends its version in its `User-Agent`, and the server refuses an older one with `426`; `/version` answers anyone. | An older CLI might misread answers or send what the server now reads differently; refusing it with which version to install is clearer than a confusing failure. Nothing new needs adding to old CLIs, which already sent `kiwi-nest/VERSION`, and `/version` lets the Action install the server's own version. |
| D32 | A preview's domain, idle timeout, backups and access are set at deploy time by the CLI rewriting the bundle's `x-kiwi-nest` (`deploy --domain`), not by the server. | One bundle serves production and every preview, the server and nodes check an ordinary bundle, and nothing new crosses the agent link. Overrides kept by the server would have to reach the node's generated Compose file and be recorded with every generation; templating the bundle would bring back the interpolation D12 refuses. |
| D33 | A LAN-only app is refused at the ingress by the TCP peer's address (`remote_ip`) against `--lan-cidr`, with the unknown host's 404, before basic auth. | No header can change the peer, so a tunnel's or proxy's requests are refused whatever `X-Forwarded-For` or `CF-Connecting-IP` they carry. Caddy's `client_ip` reads those headers from trusted proxies, and one wrong proxy setting would let a forged one in; it would also tie the check to Cloudflare. Refusing before basic auth and the gateway means a refused request wakes nothing and learns nothing; a 403 would say the name is served. DNS alone (no public record) stops nobody who sends the name through the tunnel. |
| D34 | An app calls another through its own node's gateway, at `NAME.internal`, if it lists it in `x-kiwi-nest.uses`; the gateway knows the caller by the peer's address on the caller's Docker networks, and the caller joins the callee's nest. | The peer is the only thing a container can't forge, as for D33, and the gateway already wakes idle apps and holds their leases. Going through the ingress can't tell one container from another (a node's containers reach another host masqueraded as the node), and LAN-only apps would refuse them from the ingress's own host. A callee-side allow list (`allow_from`) would need the caller's name on every request, which only an address or a token can carry; tokens in the caller's environment would leak into logs and previews. Joining the nest keeps both on one node without calls crossing to another node's gateway, which would need nodes to trust each other. Attaching the caller to the callee's network would skip the gateway (no waking) and expose all of the callee's services. |
| D35 | The web UI logs in with GitHub directly, for users an admin linked by their account's numeric ID. | Everyone who runs these clusters has a GitHub account, with its own second factor, so there's no identity service to run or pay for in between. Letting in a GitHub organization's members would give admin rights by a list kept elsewhere; linking keeps the server's users the only list, and their names in each app's history. |

## Build plan

Ten steps, each one task and one pull request into `main`. Steps 1 to 3 work on a single machine, with a local API
that the cluster steps later put behind the server. From step 4, `scripts/dev-cluster.sh` runs a server and two
nodes on one machine, each node with its own state directory, gateway port, loop-mounted btrfs file and Compose
project prefix on the shared Docker Engine. Integration tests that need Docker and btrfs are opt-in through an
environment variable.

```mermaid
flowchart LR
  S1["1 bundles + runtime"] --> S2["2 btrfs volumes"]
  S1 --> S3["3 gateway"]
  S2 --> S4["4 server + nodes"]
  S3 --> S4
  S4 --> S5["5 nests + placement"]
  S4 --> S6["6 ingress"]
  S6 --> S7["7 registry"]
  S5 --> S8["8 backups"]
  S6 --> S9["9 install, upgrade, Action"]
  S7 --> S9
  S8 --> S9
  S5 --> S10["10 web UI"]
  S8 --> S10
```

### Phase 1: one node

1. **Skeleton, bundles and the Compose runtime.** The Cargo workspace, `rust-toolchain.toml` (stable), a `Makefile`
   (`make check` runs `cargo fmt --check`, `clippy -D warnings` and `cargo test`; `make release` runs
   `cargo zigbuild` for both musl targets), CI on GitHub Actions, the version from the workspace's `Cargo.toml` plus
   the git commit, and `CLAUDE.md`. Then `kn-bundle` (safe ZIP extraction with limits on size, file count and paths;
   the Compose subset; `x-kiwi-nest`; the generated Compose file), `kn-node`'s `runtime` and `apps` modules, and
   `kiwi-nest node --standalone` with a loopback API (types in `kn-proto`) for deploy, list, inspect, logs and
   delete, used directly by the CLI. Volumes are plain directories for now.
   *Verify:* unit tests for every rule the bundle checker refuses; an integration test that deploys a two-service
   bundle (web and database), reaches it on its loopback port, redeploys it and deletes it.
2. **btrfs volumes and snapshots.** `kn-btrfs` and `kn-node`'s `volumes` module: app volumes as subvolumes; shared
   volumes in `ro`, `rw` and `snapshot` modes; `--from` with the pause-and-snapshot; the delete rules and
   `--keep-data`; mount checks before every start; `volume create|list|load|delete|delete-snapshot`.
   *Verify, on a loop-mounted btrfs file:* a preview made `--from` a database app sees its data instantly, and the
   two diverge afterwards; `btrfs filesystem du` shows the shared extents; a mount swapped for a symlink is refused
   at start; the delete refusals work.
3. **Gateway: wake and idle.** `kn-node`'s `gateway` module: proxying by Host, tracking open requests (streams and
   WebSockets included), shared starts, the starting page, stopping idle apps, the start cooldown, recovery after a
   failed upstream, and adopting running apps when the agent restarts.
   *Verify:* a request wakes a stopped app; ten concurrent requests share one start; an open WebSocket keeps an app
   awake past its timeout; a browser gets the starting page while others wait; a crashing app doesn't restart in a
   loop; restarting the agent leaves the apps running.

### Phase 2: the cluster

4. **Server and nodes.** `kiwi-nest server` (`kn-server`, with the agent link's types in `kn-proto`): SQLite and its
   migrations; join tokens swapped for node tokens; admin and deploy tokens; the agent link (long-polls, reports,
   desired state and generations, commands, bundle download by digest); the bundle store. The CLI gains clusters (a
   URL and a token), and `deploy`, `list`, `inspect`, `logs`, `suspend`, `resume` and `delete` go through the server,
   which reserves names and domains across the cluster. Nodes are picked by `--node` or the most free memory; nests
   come in step 5. Adds `scripts/dev-cluster.sh`.
   *Verify:* two nodes join and report; a duplicate domain is refused across nodes; a node killed mid-deploy
   finishes that deploy, once, when it comes back; a deploy to an offline node is refused and saves nothing;
   restarting the server loses nothing; a deploy token for `blog-pr*` can't touch `blog`.
   *Done:* `crates/kn-server/src/tests.rs` (the server with nodes played by the test), `crates/kn-node/src/agent/tests.rs`
   (the agent against a real server, with nodes killed by dropping their runtime mid-deploy) and
   `crates/kiwi-nest/tests/cluster.rs` (the real binary, Docker and btrfs). Shared volumes are created, loaded and
   deleted through the server too, placed like apps for now.
5. **Nests and placement.** Working out an app's nest and refusing mixed nests; the scheduler (filter, then score);
   `nest list`; `node list|label|cordon|uncordon|forget`; shared volumes created through the server; `inspect`
   showing the placement and why. `node forget` revokes the node's token, and a forgotten node that reconnects takes
   its apps down and sets their data aside (see [Failure and recovery](#failure-and-recovery)).
   *Verify:* a shared volume, the production app mounting it and three previews `--from` production all land on the
   volume's node; a bundle naming two nests is refused; new single-app nests spread by memory; a cordoned node gets
   no new nests; an `arch: arm64` app never lands on amd64. And the forget path:
   - forget an offline node and deploy one of its always-on apps on the other node;
   - bring the old node back: its apps' containers are removed and its data is set aside, not deleted;
   - its agent won't start again without a fresh `node join`;
   - the app only ever runs on the new node;
   - a plain network outage, or a wrong token, takes nothing down.
   *Done:* the scheduler's rules in table-driven tests (`crates/kn-server/src/scheduler.rs`); nests, cordons, labels,
   arch and forgetting through the server (`crates/kn-server/src/tests.rs`), and the backfill of a database from
   before nests (`store/nests.rs`); the forget path on nodes against a real server, with outages, wrong tokens and
   look-alike answers (`crates/kn-node/src/agent/tests.rs`); and end to end with Docker and btrfs
   (`crates/kiwi-nest/tests/cluster.rs`). `scripts/dev-cluster.sh` gained `stop`, `start` and `rejoin NODE`.
6. **Ingress.** `kn-server`'s `ingress` module generates the Caddy configuration and syncs it through the admin API;
   basic auth; the four TLS modes; the gateway listening on the private address with its ingress token; server flags
   for the ingress.
   *Verify with real Caddy:* a request through the ingress wakes an app on node B; a request without credentials
   never reaches the node; a direct request to a gateway without the token gets 403; a WebSocket through the ingress
   keeps its app awake; a restarted Caddy gets its configuration back.
   *Done:* `crates/kn-server/src/ingress/tests.rs` (the configuration in each TLS mode, the routes from the store,
   syncing with a fake admin API), the gateway's tests of its ingress listener, and
   `crates/kiwi-nest/tests/ingress.rs` (real Caddy with its internal CA, the server and two nodes, the CLI and nodes
   through the ingress; it needs `KIWI_NEST_TEST_CADDY` or `caddy` on the PATH). `scripts/dev-cluster.sh` starts
   Caddy too when it's on the PATH.
7. **Registry.** The server runs `registry:3`, served behind the ingress with token auth, with node credentials
   written on join; `kiwi-nest push` (tags and runs `docker push`); garbage collection with a grace period across
   the whole inventory; pruning on each node; the platform check.
   *Verify:* push once and deploy the image on both nodes; garbage collection keeps a tag used only on node B; a
   delete followed by a deploy doesn't re-pull within the grace period; a node's credential can't push; an
   amd64-only image is refused for an arm64 node.
   *Done:* credentials checked by the server through Caddy's forward auth (D8); `crates/kn-server/src/registry/`
   (the container, the registry's API, the checks, garbage collection; `gc.rs`'s rules in table tests, and
   `tests.rs` through the server against a fake registry: platforms, credentials, what's kept, not stopping the
   registry under a pull), the nodes' credentials and pruning (`crates/kn-node/src/agent/tests.rs`,
   `apps/tests.rs`), and `crates/kiwi-nest/tests/registry.rs` (real Caddy, `registry:3`, Docker and two nodes: push,
   pull on both nodes, a node's credential refused a push, garbage collection, pruning, a redeploy with the registry
   stopped). `scripts/dev-cluster.sh` runs the registry with the ingress, at `localhost:7443`.

### Phase 3: running it

8. **Backups and restores.** `kn-backup`: read-only snapshots through zstd to S3, R2 or SSH targets; the `send`
   format with incremental chains and weekly full backups; the `tar` format with full archives (the `tar` crate);
   several targets, each with its own format, schedule and retention; retention that never breaks a chain; opting
   out per app. Adds `backup app|volume|list`, `--restore` on deploy and `volume create` (both formats), and backups
   of the server's own state, from a consistent copy made with SQLite's online backup API.
   *Verify:* back up an app, change its data, back up again (incremental), restore on the other node and get the
   second state; a `tar` backup extracted with plain `tar` on a machine without btrfs matches file for file, owners
   and modes included; kill a node and recover its nest elsewhere; restore the server from its backup; back up the
   server while deploys are writing to its database, and the restored database passes `PRAGMA integrity_check` and
   holds every deploy that finished before the backup began; delete an app during a server backup, and the restored
   server has every bundle its database refers to; an interrupted upload leaves no backup that looks complete.
   *Done:* keys, chains and retention in `crates/kn-backup/src/key.rs`; every store (a directory, SSH through a
   stand-in `ssh`, and S3 against a real S3-compatible server with `KIWI_NEST_TEST_S3`) by one conformance test that
   includes failed and cut-off uploads; kernel `send` streams received exactly, full and incremental, and plain
   `btrfs receive` and `tar` reading the same objects (`crates/kn-backup/src/btrfs_tests.rs`, as root); hostile
   streams and archives refused; backups and restores on a node with the fake backend (tar) and with btrfs (send
   chains, kept sets, `--full`; as root) in `crates/kn-node/src/apps/tests.rs`; the server's own backup under
   concurrent deploys, the bundle-deletion race (made certain with a hook between the copy and the links), restores
   checked before anything is saved, and the schedule in `crates/kn-server/src/tests.rs`; and end to end with Docker
   and btrfs, a lost node's nest restored on another from `tar` and (as root) `send` backups, in a directory and in
   S3, and the server restored from its backup with its nodes reconnecting (`crates/kiwi-nest/tests/backup.rs`).
   CI runs the root-only tests in a job of their own (`make test-root`), and starts versitygw for S3
   (`scripts/test-s3.sh`).
9. **Install, join, upgrades and the GitHub Action.** `kiwi-nest server init`; `kiwi-nest node join URL --token`,
   which checks Docker, Compose and the btrfs mount and installs the systemd unit; `kiwi-nest upgrade`, which updates
   the server, which then offers its binary to the nodes (each downloads it, checks its checksum, swaps it in and
   restarts, one at a time, while the server talks to nodes one version behind); releases on GitHub with checksums;
   a GitHub Action that deploys previews `--from` production on pull requests and deletes them when they close.
   *Verify:* set up the first cluster, a server and two nodes on fresh Proxmox VMs on the LAN, from scratch; upgrade
   it while apps are serving, and they stay up apart from each gateway's restart; the Action creates and removes a
   preview in production's nest.
   *Done:* see [Install and upgrades](#install-and-upgrades) and [install.md](install.md). `kn-install`'s unit
   tests (the layout's installs, swaps and pruning, `SHA256SUMS`, fetching and refusing damaged files, the units and
   drop-ins, the checks, unpacking Caddy); the rollout through the server with nodes played by the test
   (`crates/kn-server/src/tests.rs`: one node at a time, halting on a refusal and on a node that doesn't come back,
   carrying on, the nodes that can't be upgraded) and older CLIs refused; a node upgrading itself against a real
   server (`crates/kn-node/src/agent/tests.rs`: a damaged release refused, a deploy in flight finished first, the
   restart into the release and the app adopted after it); the preview overrides (`kn-bundle`'s `overrides`); and
   the Action's script against a fake release (`scripts/test-action.sh`, in CI). CI also builds and tests the CLI on
   macOS, and `make check` lints the CLI-only build.
   On a real machine (one Proxmox VM, Ubuntu 24.04 with a btrfs root, server and node on the same host as the user
   asked for one VM, `--ingress internal` with LAN-only names in `/etc/hosts`, and the registry), from a `make
   release` build: `server init`, then `node join` (a bad token refused before anything was installed, then
   joined); an app with its image pushed to the registry served through the ingress; the Action's script run by
   hand as a runner would, with a local release directory, deploying `blog-pr1` into `blog`'s nest from a snapshot
   of its data with the pull request's bundle, the deploy token refused for anything but `blog-pr*`, a second push
   keeping the preview's data, and closing deleting it (twice, the second a no-op); upgrading to a 0.1.1 build, a
   rollback to 0.1.0 and upgrading again, while a probe fetched the app through the ingress ten times a second
   (4573 requests, all answered; the app's container never restarted, and the node exec'd into the new release in
   place and adopted it); an older CLI refused by the upgraded server; and a reboot, after which the units came
   back, the node after its volumes' mount, and started the app. That run found and fixed: `node join` installing
   before joining, `upgrade --from` requiring every architecture, and `upgrade` following the rollout as the older
   CLI. Not run: two separate nodes, so a rollout's turn passing from one node to the next is covered by the
   server's tests only; and the Action from GitHub itself, which needs a published release and a runner that
   reaches the cluster.
10. **Web UI.** React and Vite, embedded, with password login. Nodes (capacity, labels, online, version), nests, apps
    by node and their state, volumes and snapshots with their space, backups. Actions: suspend, resume, logs, back
    up now, cordon.
    *Verify:* against the dev cluster; logs open for an app on each node; a cordoned node shows as cordoned.
    *Done:* `web/` (see [Web UI](#web-ui)), served by `kn-server`'s `ui`; users, logins, sessions and the checks on
    requests with the cookie in `crates/kn-server/src/ui.rs` and `store/users.rs`, and over HTTP in
    `crates/kn-server/src/tests.rs` (cross-site and non-JSON requests refused, sessions ending, lockouts); each
    app's command history (commands now record their target and caller, migration 6); nodes measuring their
    volumes' space (`kn-btrfs`'s `usage`, tested on btrfs against real snapshots, and `kn-node`'s `apps/usage`,
    grouped as nests need it) and reporting each app's last activity through the gateway. `make check` typechecks
    the UI, CI builds it, and it was driven in a browser against `scripts/dev-cluster.sh`: logs for an app on each
    node, a node cordoned from the UI showing as cordoned (and refusing a new nest), a suspended app woken from the
    UI, and a backup made from it.

## Later

- **Moving a nest and draining a node.** A move suspends the nest, sends each subvolume to the new node (snapshots
  sent against their parent, so they keep sharing space), updates the desired state for both nodes, switches the
  ingress routes and deletes the originals. Nothing ties an app to its node apart from the server's record.
- **Managed Cloudflare tunnels** at the ingress, for clusters that can't take inbound traffic.
- **Several ingresses**, or nodes on different networks in one cluster.
- **Dump hooks** for apps that can't recover from a crash-consistent snapshot.

## Risks

- **Nests fill nodes.** A popular app with many previews can outgrow its node, since a nest is never split.
  `inspect` and the UI show each nest's memory and disk, deploy warns, previews can idle out, and moving a nest is the
  eventual fix.
- **btrfs quirks.** A full btrfs filesystem fails writes unpredictably, and snapshots make free space hard to read.
  Nodes report unallocated space as well as free space; placement keeps headroom, and the UI warns below 10% of
  either.
- **Single points of failure.** If the server's host is down, so is the ingress: every app is unreachable even though
  apps keep running. Accepted, since this isn't HA. The server's state is backed up (step 8).
- **The private network, and plain traffic on the LAN.** Traffic between the ingress and the gateways crosses the LAN
  unencrypted, ingress token included. That's acceptable on a home LAN: gateways are firewalled to the server VM, and
  nodes reach the server's API over HTTPS, so node tokens never cross the LAN in the clear. Someone who can sniff
  the LAN can read an ingress token, and with it skip the ingress's basic auth for that node's apps; the firewall
  still keeps them off the gateway. WireGuard between the VMs can be added later without changing kiwi-nest.
- **LAN-only apps trust the LAN's addresses.** Anything whose connections come from `--lan-cidr` is served, so a
  proxy on the LAN that passes public traffic on (other than a `--trusted-proxy`, which is refused) makes that
  traffic look local, and so does a range that takes in a tunnel's connector. A LAN client reaching the ingress over
  IPv6 needs its prefix listed too. The ranges are the administrator's to get right; the docs say what to leave
  out.
- **Calls between apps trust the container's address.** The internal gateway takes a connection from an address in
  an app's Docker network as that app's. A container can't forge that over TCP (it would have to answer from
  another network's address), but anything on the node's host can bind such an address, so the host is trusted, as
  it is with the loopback gateway; and a container given `NET_ADMIN` could move itself, which kiwi-nest refuses.
  Basic auth and LAN-only access don't apply to these calls, so an app's `uses` is the whole permission, checked
  against deploy tokens at deploy time.
- **Caddy's admin API.** It listens on loopback without authentication, as Caddy's does, so anything running on the
  server's host can read the configuration (the nodes' ingress tokens, the bcrypt hashes) and change it. The
  server's host is expected to run nothing else untrusted. Caddy keeps the configuration only in memory.
- **The registry on loopback.** It checks no credentials itself, so anything on the server's host can push to it or
  delete from it directly. The same expectation applies.
- **Images are shared.** Any deploy token may push any repository, so a preview's CI could overwrite production's
  tag. Whoever can deploy is trusted (see the non-goals); production can name images by digest, or by tags that
  only its own pipeline pushes.
- **Nodes choose their ingress address.** The ingress dials whatever address a node reports, so a compromised node
  could point its apps' domains at another service the server's host or the private network can reach. Routes to
  Caddy's admin API and the server's own API are refused (and logged); anything else is trusted, as nodes are (see
  the non-goals).
- **Crash-consistent snapshots.** `--from` and backups capture data like a power cut. That's fine for SQLite and
  PostgreSQL; an app that can't recover from a crash would need a dump hook (Later).
- **Backups hold credentials on every node.** Nodes get the targets' credentials from the server, so a node can
  read and delete every backup in its targets. Accepted, as whoever controls a node already controls its apps; a
  bucket's own versioning or object lock is the defence against a node gone bad.
- **`send` needs root.** The kernel only lets root send subvolumes, so a node run without root (development) can
  only back up to `tar` targets.
