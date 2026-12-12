# Installing kiwi-nest

This sets up a cluster from scratch: one machine as the server and the ingress, and one or more nodes that run the
apps. It's the same for two VMs on a home LAN as for a few machines in a VPC. The design is in
[design.md](design.md); this is the how-to.

- [What you need](#what-you-need)
- [Getting kiwi-nest](#getting-kiwi-nest)
- [The server](#the-server)
- [Nodes](#nodes)
- [Your workstation](#your-workstation)
- [Previews from pull requests](#previews-from-pull-requests)
- [Upgrades and rollbacks](#upgrades-and-rollbacks)
- [Each host's own settings](#each-hosts-own-settings)
- [Where things are](#where-things-are)

## What you need

- **Machines**: Linux, amd64 or arm64, with systemd. One is the server; it runs the ingress (Caddy) and, if you
  want one, the image registry. It can be a node too. Every node needs **Docker Engine with the Compose plugin**,
  and a **btrfs filesystem** for app data: a disk of its own, or a loop-mounted file (below). The server's host needs
  Docker only for the registry.
- **A private network** between them: a LAN, a VPC, WireGuard or Tailscale. Nodes connect out to the server's API
  over HTTPS; the ingress reaches each node's gateway on the node's private address (port 7382), which should be
  firewalled so only the server's host reaches it.
- **DNS**: a name for the server's API (`kn.example.com`), the registry's if you run one (`registry.example.com`)
  and the apps' (a wildcard, `*.example.com`), all pointing at the server's host.
- **A TLS mode** for the ingress:
  - `acme`: certificates from Let's Encrypt (or ZeroSSL), for names the internet can reach on ports 80 and 443.
  - `internal`: Caddy's own CA, for a cluster reached only on the LAN or over a VPN. Nodes, the CLI and Docker then
    trust that CA's root, which the server writes to `/var/lib/kiwi-nest-server/ingress-ca.crt`.
  - `certs`: certificates you get some other way (a DNS-01 wildcard, say), as `.pem` files in a directory.
  - `http`: plain HTTP, behind a proxy or tunnel of your own that does TLS.

## Getting kiwi-nest

Every release on [GitHub](https://github.com/dire-kiwi/kiwi-nest/releases) has one file per target and a
`SHA256SUMS` listing them: `kiwi-nest-VERSION-x86_64-unknown-linux-musl` and `…-aarch64-unknown-linux-musl` (static
binaries: server, node and CLI in one), and the CLI for macOS, `…-aarch64-apple-darwin` and `…-x86_64-apple-darwin`.
Download yours and check it:

```sh
V=0.3.0   # the release
T=x86_64-unknown-linux-musl
curl -fLO https://github.com/dire-kiwi/kiwi-nest/releases/download/v$V/kiwi-nest-$V-$T
curl -fLO https://github.com/dire-kiwi/kiwi-nest/releases/download/v$V/SHA256SUMS
sha256sum --check --ignore-missing SHA256SUMS     # macOS: shasum -a 256 --check --ignore-missing SHA256SUMS
chmod +x kiwi-nest-$V-$T
```

`server init` and `node join` install the binary they're run from, so run them from that file; afterwards
`kiwi-nest` is on the PATH (`/usr/local/bin/kiwi-nest`). A build of your own (`make release`, which writes the same
files into `dist/`) works the same way.

## The server

On the server's host, as root:

```sh
sudo ./kiwi-nest-$V-$T server init \
  --api-domain kn.example.com \
  --ingress acme --acme-email you@example.com \
  --registry-domain registry.example.com        # optional; needs Docker on this host
```

Other modes: `--ingress internal`, `--ingress certs --certs-dir /etc/kiwi-nest/certs`, `--ingress http`. Add
`--backup-targets /etc/kiwi-nest/backup-targets.yaml` for backups (see the design's Backups; the file, and the
files it names, must be readable by the `kiwi-nest` user, say `root:kiwi-nest` mode 0640). If something else on
the host has `127.0.0.1:2019` (another Caddy's admin API, say), give the ingress's Caddy another address for its
admin API: `--caddy-admin 127.0.0.1:2029` (or `http://127.0.0.1:2029`).

It checks the machine (ports 80 and 443 and Caddy's admin address free, Docker for the registry), then:

- installs itself as a release under `/usr/local/lib/kiwi-nest`, linked from `/usr/local/bin/kiwi-nest`;
- makes the users `kiwi-nest` (the server) and `kiwi-nest-caddy` (the ingress), and the server's state directory,
  `/var/lib/kiwi-nest-server`;
- installs Caddy (a pinned release, downloaded and checked against the SHA-512 kiwi-nest records; `--caddy FILE`
  uses one you have), with nothing but its admin API on loopback (`/etc/kiwi-nest/caddy.json`): the server
  configures the rest;
- writes the units `kiwi-nest-server.service` and `kiwi-nest-caddy.service`, and the server's flags in
  `kiwi-nest-server.service.d/host.conf` (with `--caddy-admin`, if it isn't the default);
- makes the first admin token and prints it straight away, before starting anything, so a unit that fails to start
  doesn't lose it. It's shown only then: copy it before you go on;
- enables and starts the units, and prints the commands to use the token.

If a unit doesn't stay up, init shows the end of its journal; fix that and run it again. Running it again rewrites
the units and the drop-in from its flags (keeping the drop-in's `--caddy-admin` when it isn't given), and makes no
new token: use the one the first run printed.

### Behind a tunnel, with apps only for the LAN

One ingress can serve public apps through a proxy or tunnel and keep others for the LAN. Say a Cloudflare tunnel's
connector (`cloudflared`) runs on the server's host and sends `*.example.com` to `https://localhost:443`, and the
LAN is `192.168.50.0/24`:

```sh
sudo ./kiwi-nest-$V-$T server init \
  --api-domain kn.example.com --ingress certs --certs-dir /etc/kiwi-nest/certs \
  --trusted-proxy 127.0.0.1 \
  --lan-cidr 192.168.50.0/24 \
  --infra-access lan                            # optional: the API, web UI and registry for the LAN only too
```

- `--trusted-proxy 127.0.0.1` names the connector as a proxy, so apps are told the visitor's address (Caddy reads
  `X-Forwarded-For` from the right, past the trusted proxies), not the connector's.
- `--lan-cidr` (repeatable) is where the LAN's clients connect from. An app whose bundle says
  `x-kiwi-nest.access: lan` (or deployed with `--access lan`) is served only to connections from there; anything
  else gets the ingress's 404 for an unknown host, before basic auth, and the app isn't woken. The check is the
  connection's own address, never a header, so every request through the tunnel (which comes from the connector, on
  127.0.0.1) is refused, whatever name or headers it uses.
- So leave every proxy and connector out of the ranges, loopback included when one runs on the ingress's host. A
  `--trusted-proxy` inside a LAN range is refused. If LAN clients may reach the ingress over IPv6, list their
  prefix too. The machines that connect to the API (nodes, the CLI on the server's host) must use its LAN address,
  not `localhost`, when `--infra-access lan`.

On a running server, the same flags go in its drop-in (see [each host's own settings](#each-hosts-own-settings)).
`kiwi-nest inspect APP` and `list` show an app's access; the web UI marks LAN-only apps.

## Nodes

**btrfs.** A spare disk is simplest:

```sh
mkfs.btrfs /dev/sdb
mkdir -p /var/lib/kiwi-nest/volumes
echo '/dev/sdb /var/lib/kiwi-nest/volumes btrfs defaults 0 0' >> /etc/fstab
mount /var/lib/kiwi-nest/volumes
```

Or a file on the root filesystem, loop-mounted:

```sh
truncate -s 50G /var/lib/kiwi-nest-volumes.btrfs
mkfs.btrfs /var/lib/kiwi-nest-volumes.btrfs
mkdir -p /var/lib/kiwi-nest/volumes
echo '/var/lib/kiwi-nest-volumes.btrfs /var/lib/kiwi-nest/volumes btrfs loop 0 0' >> /etc/fstab
mount /var/lib/kiwi-nest/volumes
```

**Join.** Make a join token (on your workstation, once the cluster is added there, or on the server's host with
`--server http://127.0.0.1:7400 --token ADMIN`): `kiwi-nest token create join`. Then on the node, as root:

```sh
sudo ./kiwi-nest-$V-$T node join https://kn.example.com --token knj_…
# with --ingress internal, add: --ca-cert ingress-ca.crt   (copied from the server)
```

It checks everything first and lists every problem at once: Docker and the Compose plugin, the volumes directory
(`--volumes-dir`, `/var/lib/kiwi-nest/volumes` by default) on btrfs and in `/etc/fstab`, the node's private address
(`--address`; by default the address it reaches the server from, which must be private unless
`--allow-public-address`), and that the server answers. Then it joins (so a bad token fails here), installs itself,
writes `kiwi-nest-node.service` and its `host.conf` (which also makes the unit wait for the volumes' mount), and
starts it. With `--ca-cert` and a registry, Docker is told to trust the CA for the registry too
(`/etc/docker/certs.d/REGISTRY/ca.crt`). `--name`, `--label disk=ssd` and `--allow-host-path DIR` are as for
`kiwi-nest node`.

**Firewall** the gateway's port to the server's host; `node join` prints the address. With ufw:

```sh
ufw allow from 192.168.1.10 to any port 7382 proto tcp
ufw deny 7382/tcp
```

Calls between apps (`x-kiwi-nest.uses`) go to the gateway's internal listener, on Docker's bridge (`docker0`, such as
172.17.0.1) port 7383 by default (`--internal-listen`; `auto` is decided when the node starts, so restart it after
installing Docker). A host firewall must let the apps' Docker networks reach it; ufw drops them by default:

```sh
ufw allow from 172.16.0.0/12 to 172.17.0.1 port 7383 proto tcp   # Docker's default address pools
```

## Your workstation

Install the CLI for your machine as above, somewhere on your PATH, then:

```sh
kiwi-nest cluster add home https://kn.example.com --token kna_…     # --ca-cert ingress-ca.crt with internal
kiwi-nest node list
kiwi-nest deploy blog ./blog                                       # see the design's Bundles
kiwi-nest user add you                                             # for the web UI, at https://kn.example.com
```

The CLI must be at least as new as the server: an older one is refused with a message saying which version to get.

### Logging in with GitHub

The web UI's users can log in with their GitHub accounts instead of a password:

1. Make an OAuth app on GitHub (Settings → Developer settings → OAuth Apps), with the callback URL
   `https://kn.example.com/v1/session/github/callback` (your `--api-domain`), and generate a client secret. GitHub
   doesn't have to reach that address, only your browser does, so a LAN-only API is fine. One app can serve
   several clusters: add each one's URL as another redirect URI. Leave wildcard matching off.
2. On the server's host, save the secret where only the server reads it:

   ```sh
   sudo install -d -m 0755 /etc/kiwi-nest
   sudo install -m 0640 -g kiwi-nest /dev/stdin /etc/kiwi-nest/github-client-secret   # paste it, then Ctrl-D
   ```

3. Add `--github-client-id ID --github-client-secret-file /etc/kiwi-nest/github-client-secret` to the server's flags
   (in its [drop-in](#each-hosts-own-settings), or to `server init`) and restart it.
4. Link each user to their account: `kiwi-nest user github you YOUR-GITHUB-LOGIN`.

Only linked accounts get in, each as its user, who may do what an admin token may. `kiwi-nest user list` shows the
links, and `kiwi-nest user github you --unlink` removes one and logs the user out. The password still works.

## Previews from pull requests

The repository's own GitHub Action (`action.yml` at the root of this repository) deploys each pull request's
preview `--from` production, so it lands in production's nest and starts from a snapshot of production's data, and
deletes it when the pull request closes. Make a deploy token that can only manage the previews, and may use
production as `--from`:

```sh
kiwi-nest token create deploy --name blog-previews --pattern 'blog-pr*' --from blog
```

Put it in the repository's secrets as `KIWI_NEST_PREVIEW_TOKEN`, and add a workflow:

```yaml
name: Preview
on:
  pull_request:
    types: [opened, synchronize, reopened, closed]
concurrency: preview-${{ github.event.number }}
jobs:
  preview:
    runs-on: ubuntu-latest      # it must reach the server's API: a self-hosted runner for a LAN-only cluster
    steps:
      - uses: actions/checkout@v4
      - uses: dire-kiwi/kiwi-nest@v0.3.0
        id: preview
        with:
          server: https://kn.example.com
          token: ${{ secrets.KIWI_NEST_PREVIEW_TOKEN }}
          app: blog
          domain: "{name}.example.com"     # blog-pr12.example.com
          bundle: .
      - run: echo "${{ steps.preview.outputs.url }}"
```

The Action installs the CLI of the server's version (or `version:`), checked against the release's `SHA256SUMS`,
and deploys `blog-prNUMBER` with the domain given, `idle_timeout: 10m` and no scheduled backups (`idle-timeout:` and
`backups:` change that, and `access: lan` makes previews LAN-only; they're applied with `kiwi-nest deploy --domain
--idle-timeout --no-backups --access`, which rewrite the bundle's `x-kiwi-nest` as it's uploaded). The first deploy snapshots production's volumes; later pushes keep
the preview's data. `ca-cert:` takes the internal CA's PEM, from a secret.

## Upgrades and rollbacks

On the server's host, as root:

```sh
sudo kiwi-nest upgrade                 # the latest release; --version 0.3.0 for another
sudo kiwi-nest upgrade --from ./dist   # or a directory of release files with their SHA256SUMS
```

It downloads the release for every Linux target (a release of your own may have only some: the server then
can't offer the others to nodes, and says so) and checks each against `SHA256SUMS`, checks this machine's runs,
copies the server's database (to `/var/lib/kiwi-nest-server/upgrades/`), makes the release current, rewrites the
units (never the drop-ins) and restarts the server. The new server then **upgrades the nodes itself, one at a
time**: each downloads its architecture's release from the server, checks its size and checksum and that it runs,
finishes what it's applying, swaps the release in and restarts into it. Apps keep running; each node's gateway is
down for the moment its agent restarts. Once a node polls again running the new release, the next one's turn comes.

With an admin token in reach (a cluster added for root, or `--server` and `--token`), `upgrade` follows the
rollout; otherwise `kiwi-nest upgrade status` from your workstation shows it (`--wait` follows it). A node that refuses the release, or
doesn't come back running it within three minutes, **halts the rollout**, so a bad release stops at one node:
`upgrade status` says why, and `kiwi-nest upgrade nodes` carries on (trying that node again). The server keeps
serving nodes one agent-link version behind it, so a cluster mid-rollout works as usual. Nodes from before upgrades
existed, or not installed by `node join`, are listed as `manual`: run `sudo kiwi-nest upgrade` on them.

Old releases stay installed (the three newest, with `--keep`), so:

```sh
sudo kiwi-nest rollback            # the previous release; or rollback 0.2.0
```

makes it current again and restarts what's installed on the machine. If the newer release changed the server's
database, the older server refuses it ("from a newer kiwi-nest"): stop the server, put back the copy from
`/var/lib/kiwi-nest-server/upgrades/` as `server.sqlite` (removing `server.sqlite-wal` and `-shm`), and start it;
what changed since is lost. Nodes newer than a rolled-back server keep their release; roll them back too, on each,
if the server can't talk to them.

## Each host's own settings

The units are the same everywhere, and upgrades rewrite them. Each host's own flags are in a drop-in that upgrades
never touch:

```ini
# /etc/systemd/system/kiwi-nest-node.service.d/host.conf
[Unit]
RequiresMountsFor=/var/lib/kiwi-nest/volumes
[Service]
Environment="KIWI_NEST_ARGS=--server https://kn.example.com --name node-a --ingress-listen 192.168.1.21:7382 --volumes-dir /var/lib/kiwi-nest/volumes"
```

Change the flags there (any of `kiwi-nest node --help`'s, or `server --help`'s for the server), or add drop-ins of
your own beside it (`Environment=KIWI_NEST_LOG=debug` in `debug.conf`, say), then `systemctl daemon-reload` and
restart the unit. Flags can't hold spaces or quotes.

Caddy's boot configuration, `/etc/kiwi-nest/caddy.json`, follows the server's `--caddy-admin`: `server init`,
`upgrade` and `rollback` write it from the drop-in. After changing `--caddy-admin` by hand, run
`sudo kiwi-nest units` (which writes it) and restart `kiwi-nest-caddy` and then `kiwi-nest-server`.

## Where things are

```text
/usr/local/lib/kiwi-nest/releases/VERSION/kiwi-nest   each release; dist/ beside it on the server's host
/usr/local/lib/kiwi-nest/current -> releases/VERSION  the one in use
/usr/local/bin/kiwi-nest                              -> current/kiwi-nest
/usr/local/lib/kiwi-nest/caddy/caddy                  the ingress's Caddy
/etc/systemd/system/kiwi-nest-{server,caddy,node}.service, and *.service.d/host.conf
/etc/kiwi-nest/caddy.json                             Caddy's boot configuration: its admin API on loopback (--caddy-admin)
/etc/kiwi-nest/server-ca.crt                          on nodes: the CA given to `node join --ca-cert`
/var/lib/kiwi-nest-server/                            the server's database, bundles, registry, ingress CA
/var/lib/kiwi-nest-caddy/                             Caddy's certificates and ACME account
/var/lib/kiwi-nest/                                   a node's state; its volumes in volumes/ (btrfs)
```

Logs: `journalctl -u kiwi-nest-server`, `-u kiwi-nest-caddy`, `-u kiwi-nest-node`.
