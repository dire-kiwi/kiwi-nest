//! The server and the node: their flags, and running them. Not in the CLI-only build (the macOS one).

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, bail};
use clap::Subcommand;

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum IngressMode {
    /// The server doesn't configure an ingress.
    None,
    /// HTTPS, with certificates from an ACME CA (Let's Encrypt and ZeroSSL by default).
    Acme,
    /// HTTPS, with certificates from Caddy's internal CA, for clusters reached only over a VPN.
    Internal,
    /// HTTPS, with the certificates in --certs-dir, obtained elsewhere (such as a DNS-01 wildcard).
    Certs,
    /// Plain HTTP, behind another proxy or a tunnel that handles TLS.
    Http,
}

#[derive(clap::Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct ServerArgs {
    #[command(subcommand)]
    pub cmd: Option<ServerCommand>,
    /// The address to listen on, for the CLI and the nodes (directly, or through the ingress at --api-domain).
    #[arg(long, default_value = "127.0.0.1:7400")]
    pub listen: SocketAddr,
    /// Where the server keeps its database and bundles.
    #[arg(
        long,
        env = "KIWI_NEST_SERVER_STATE_DIR",
        default_value = "/var/lib/kiwi-nest-server"
    )]
    pub state_dir: PathBuf,
    /// The longest a node's poll is held open, such as 25s.
    #[arg(long, default_value = "25s")]
    pub poll_timeout: String,
    /// Memory kept back on every node when placing nests, for the system and Docker, such as 512m or 1g.
    #[arg(long, default_value = "512m")]
    pub memory_reserve: String,
    /// The share of an idling app's `mem_limit` that placement counts against its node, from 0 to 1.
    #[arg(long, default_value = "0.5")]
    pub idle_memory_factor: f64,
    /// A node that hasn't polled for this long is offline.
    #[arg(long, default_value = "15s")]
    pub offline_after: String,
    /// The cluster's ingress: the Caddy the server configures, and how it gets certificates.
    #[arg(long, value_enum, default_value = "none")]
    pub ingress: IngressMode,
    /// Caddy's admin API, on loopback.
    #[arg(long, default_value = "http://127.0.0.1:2019", value_name = "URL")]
    pub caddy_admin: String,
    /// The domain the ingress publishes the server's API at, such as kn.example.com, for nodes and the CLI.
    #[arg(long, value_name = "DOMAIN")]
    pub api_domain: Option<String>,
    /// The ingress's port for HTTP (in the HTTPS modes, it redirects to HTTPS).
    #[arg(long, default_value_t = 80)]
    pub http_port: u16,
    /// The ingress's port for HTTPS.
    #[arg(long, default_value_t = 443)]
    pub https_port: u16,
    /// With --ingress acme: the email address for the ACME account.
    #[arg(long, value_name = "EMAIL")]
    pub acme_email: Option<String>,
    /// With --ingress acme: the ACME CA's directory URL [default: Let's Encrypt, then ZeroSSL].
    #[arg(long, value_name = "URL")]
    pub acme_ca: Option<String>,
    /// With --ingress certs: the folder of certificates, as .pem files each holding a certificate chain and its key.
    #[arg(long, value_name = "DIR")]
    pub certs_dir: Option<PathBuf>,
    /// A proxy in front of the ingress whose X-Forwarded-For is believed, as an address or CIDR range (repeatable).
    #[arg(long = "trusted-proxy", value_name = "CIDR")]
    pub trusted_proxies: Vec<String>,
    /// The LAN's addresses, as an address or CIDR range (repeatable): LAN-only apps (`x-kiwi-nest.access: lan`) are
    /// served only to connections from them. Leave out every proxy and tunnel connector, loopback included when
    /// one runs on the ingress's host: its requests come from its own address.
    #[arg(long = "lan-cidr", value_name = "CIDR")]
    pub lan_cidrs: Vec<String>,
    /// Who the API's domain (with the web UI) and the registry's are served to: public, or lan (only to
    /// --lan-cidr's addresses; nodes and the CLI must then reach them from there).
    #[arg(long, default_value = "public", value_name = "ACCESS", value_parser = ["public", "lan"])]
    pub infra_access: String,
    /// Let the web UI's users log in with GitHub, through this OAuth app's client ID. Its callback URL must be
    /// https://API_DOMAIN/v1/session/github/callback. `kiwi-nest user github` links users to their accounts.
    #[arg(long, value_name = "ID", requires_all = ["github_client_secret_file", "api_domain"])]
    pub github_client_id: Option<String>,
    /// The file holding the OAuth app's client secret.
    #[arg(long, value_name = "FILE", requires = "github_client_id")]
    pub github_client_secret_file: Option<PathBuf>,
    /// How often the ingress's configuration is checked, so a restarted Caddy gets it back.
    #[arg(long, default_value = "10s")]
    pub ingress_sync: String,
    /// Run the cluster's image registry, served by the ingress at this domain, such as registry.example.com.
    #[arg(long, value_name = "DOMAIN")]
    pub registry_domain: Option<String>,
    /// The registry's image.
    #[arg(long, default_value = "registry:3", value_name = "IMAGE")]
    pub registry_image: String,
    /// Where the registry's container is published, on loopback, for the ingress.
    #[arg(long, default_value = "127.0.0.1:5000", value_name = "ADDR")]
    pub registry_listen: SocketAddr,
    /// The registry's container's name.
    #[arg(long, default_value = "kiwi-nest-registry", value_name = "NAME")]
    pub registry_container: String,
    /// How long garbage collection keeps a tag after it was pushed, or an app stopped using it.
    #[arg(long, default_value = "24h")]
    pub registry_grace: String,
    /// How often the registry's garbage is collected.
    #[arg(long, default_value = "6h")]
    pub registry_gc_interval: String,
    /// The Docker CLI, for the registry's container.
    #[arg(long, default_value = "docker")]
    pub docker: PathBuf,
    /// The backup targets: a YAML (or JSON) file of `targets:`, each with its storage (`s3`, `ssh` or `dir`),
    /// `format`, `every` and `keep`. Nodes get them from the server.
    #[arg(long, env = "KIWI_NEST_BACKUP_TARGETS", value_name = "FILE")]
    pub backup_targets: Option<PathBuf>,
    /// How often to look for scheduled backups that are due.
    #[arg(long, default_value = "1m")]
    pub backup_check: String,
}

#[derive(Subcommand)]
pub enum ServerCommand {
    /// Set this machine up as the cluster's server, as root: its user, state directory and systemd units, the
    /// ingress's Caddy, and a first admin token.
    Init(Box<crate::install::InitArgs>),
    /// Restore the server's state (its database and bundles) from a backup into an empty state directory; then
    /// start the server on it. Nodes keep their tokens, and reconnect.
    Restore {
        /// The backup's key, such as server/20261106T030000Z.tar.zst (`backup list server` shows them).
        key: String,
        /// Where the server keeps its database and bundles.
        #[arg(
            long,
            env = "KIWI_NEST_SERVER_STATE_DIR",
            default_value = "/var/lib/kiwi-nest-server"
        )]
        state_dir: PathBuf,
        /// The backup targets, as for the server.
        #[arg(long, env = "KIWI_NEST_BACKUP_TARGETS", value_name = "FILE")]
        backup_targets: PathBuf,
        /// The target the key is in [default: the first that has it].
        #[arg(long, value_name = "TARGET")]
        target: Option<String>,
    },
}

#[derive(clap::Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct NodeArgs {
    #[command(subcommand)]
    pub cmd: Option<NodeCommand>,
    /// Run on its own, with a local API on loopback (rather than joined to a server).
    #[arg(long)]
    pub standalone: bool,
    /// The one-time token that lets this node join the server (--server), the first time it starts.
    #[arg(long, env = "KIWI_NEST_JOIN_TOKEN", hide_env_values = true)]
    pub join_token: Option<String>,
    /// The node's name in the cluster [default: the host name].
    #[arg(long)]
    pub name: Option<String>,
    /// A label for placement, as KEY=VALUE (repeatable).
    #[arg(long = "label", value_name = "KEY=VALUE")]
    pub labels: Vec<String>,
    /// The address of the standalone API; it must be loopback.
    #[arg(long, default_value = "127.0.0.1:7380")]
    pub listen: SocketAddr,
    /// The address of the gateway, which proxies requests to apps by Host, on loopback.
    #[arg(long, default_value = "127.0.0.1:7381")]
    pub gateway_listen: SocketAddr,
    /// Where the gateway listens for the cluster's ingress: the node's address on the private network, such as
    /// 10.0.0.5:7382. Requests there need the node's ingress token, which the ingress adds.
    #[arg(long, value_name = "ADDR")]
    pub ingress_listen: Option<SocketAddr>,
    /// Where the gateway listens for apps calling the apps they use (`x-kiwi-nest.uses`, at
    /// http://NAME.internal:PORT): an address of this host that containers reach. `auto` is Docker's bridge
    /// (docker0) on port 7383, if it's there and free; `off` turns calls between apps off.
    #[arg(long, value_name = "ADDR|auto|off", default_value = "auto")]
    pub internal_listen: kn_node::InternalListen,
    /// Where the node keeps its state, bundles and generated files.
    #[arg(long, env = "KIWI_NEST_STATE_DIR", default_value = "/var/lib/kiwi-nest")]
    pub state_dir: PathBuf,
    /// Where apps' volumes live, as btrfs subvolumes: a directory on btrfs, reached without symlinks
    /// [default: STATE_DIR/volumes].
    #[arg(long, env = "KIWI_NEST_VOLUMES_DIR")]
    pub volumes_dir: Option<PathBuf>,
    /// Put before each app's name to make its Compose project name.
    #[arg(long, default_value = "kn-")]
    pub project_prefix: String,
    /// The loopback ports for apps, as FIRST-LAST.
    #[arg(long, default_value = "30000-39999")]
    pub ports: String,
    /// A host directory that bundles may mount (repeatable).
    #[arg(long = "allow-host-path", value_name = "DIR")]
    pub allow_host_paths: Vec<PathBuf>,
    /// The Docker CLI.
    #[arg(long, default_value = "docker")]
    pub docker: PathBuf,
    /// How long a deploy waits for the app to be running and healthy, such as 90s or 5m.
    #[arg(long, default_value = "5m")]
    pub up_timeout: String,
    /// How long starting a stopped app for a request may take, until it's healthy and its port answers.
    #[arg(long, default_value = "2m")]
    pub start_timeout: String,
    /// After a start fails, how long requests are refused before one may try again (`resume` doesn't wait).
    #[arg(long, default_value = "15s")]
    pub start_cooldown: String,
    /// How long an image an app stopped using (redeployed with others, or deleted) is kept, so deploying it again
    /// doesn't pull it.
    #[arg(long, default_value = "24h")]
    pub image_grace: String,
    /// How often images that nothing uses (beyond the grace period) are removed; 0 for never.
    #[arg(long, default_value = "1h")]
    pub prune_interval: String,
    /// A standalone node's backup targets, as for the server (a node joined to a server uses the server's).
    #[arg(long, env = "KIWI_NEST_BACKUP_TARGETS", value_name = "FILE")]
    pub backup_targets: Option<PathBuf>,
    /// How often to measure the space each volume and snapshot takes (reading every file's extents); 0 never.
    #[arg(long, default_value = "5m")]
    pub usage_interval: String,
}

#[derive(clap::Subcommand)]
pub enum NodeCommand {
    /// Set this machine up as a node of the server at URL, as root: checks Docker, Compose, the btrfs volumes
    /// directory and the private address, joins with a join token, and installs and starts the node's systemd
    /// unit.
    Join(Box<crate::install::JoinArgs>),
    #[command(flatten)]
    Cluster(kn_cli::NodeCommand),
}

pub fn duration(flag: &str, value: &str) -> anyhow::Result<Duration> {
    let secs = kn_bundle::manifest::parse_duration(value).with_context(|| format!("bad {flag} {value}"))?;
    Ok(Duration::from_secs(secs))
}

fn parse_ports(s: &str) -> anyhow::Result<std::ops::RangeInclusive<u16>> {
    let (a, b) = s
        .split_once('-')
        .context("ports must be FIRST-LAST, such as 30000-39999")?;
    let (a, b): (u16, u16) = (a.trim().parse()?, b.trim().parse()?);
    if a == 0 || b < a {
        bail!("bad port range {s}");
    }
    Ok(a..=b)
}

/// Makes a directory absolute without needing it to exist.
pub fn absolute(p: PathBuf) -> anyhow::Result<PathBuf> {
    Ok(std::path::absolute(&p)?)
}

/// The machine's name, as a node name: lowercase letters, digits and `-`.
pub fn host_name() -> String {
    let raw = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    let name: String = raw
        .trim()
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let name = name.trim_matches('-').to_string();
    if name.is_empty() { "node".into() } else { name }
}

/// Reads a targets file, with the files its targets name (S3 secret keys, SSH keys and known hosts) read in, so the
/// nodes the server hands them to needn't have those files.
fn read_targets(path: &std::path::Path) -> anyhow::Result<Vec<kn_proto::backup::TargetConfig>> {
    let targets = kn_backup::target::read(path)?;
    // Checked now, so a mistake stops the start rather than the first backup.
    kn_backup::target::open_all(targets.clone())
        .with_context(|| format!("the backup targets in {}", path.display()))?;
    Ok(targets)
}

pub async fn server(global: &kn_cli::GlobalArgs, args: ServerArgs) -> anyhow::Result<()> {
    if let Some(ServerCommand::Init(init)) = args.cmd {
        return crate::install::server_init(global, *init).await;
    }
    if let Some(ServerCommand::Restore {
        key,
        state_dir,
        backup_targets,
        target,
    }) = args.cmd
    {
        let targets = kn_backup::target::open_all(read_targets(&backup_targets)?)?;
        let msg = kn_server::backups::restore(&absolute(state_dir)?, &targets, target.as_deref(), &key).await?;
        println!("{msg}");
        return Ok(());
    }
    let (mut cfg, listen) = config(args)?;
    cfg.releases = releases();
    kn_server::run(cfg, listen).await
}

/// The server's configuration from its flags, checked.
pub fn config(args: ServerArgs) -> anyhow::Result<(kn_server::ServerConfig, SocketAddr)> {
    let mut cfg = kn_server::ServerConfig::new(absolute(args.state_dir)?);
    if let Some(f) = &args.backup_targets {
        cfg.backup_targets = read_targets(f)?;
    }
    cfg.backup_check_interval = duration("--backup-check", &args.backup_check)?;
    cfg.poll_timeout = duration("--poll-timeout", &args.poll_timeout)?;
    cfg.offline_after = duration("--offline-after", &args.offline_after)?;
    cfg.scheduler.memory_reserve = kn_server::bundles::parse_bytes(&args.memory_reserve)
        .with_context(|| format!("bad --memory-reserve {}", args.memory_reserve))?;
    if !(0.0..=1.0).contains(&args.idle_memory_factor) {
        bail!("--idle-memory-factor must be between 0 and 1");
    }
    cfg.scheduler.idle_factor = args.idle_memory_factor;
    if cfg.poll_timeout.is_zero() || cfg.poll_timeout.as_secs() > kn_proto::agent::MAX_POLL_SECS {
        bail!(
            "--poll-timeout must be between 1s and {}s",
            kn_proto::agent::MAX_POLL_SECS
        );
    }
    if let (Some(id), Some(file), Some(domain)) =
        (args.github_client_id, &args.github_client_secret_file, &args.api_domain)
    {
        let secret = std::fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
        let secret = secret.trim();
        if id.trim().is_empty() || secret.is_empty() {
            bail!("--github-client-id and the file of --github-client-secret-file can't be empty");
        }
        // With `--ingress http`, the proxy in front handles TLS, on its usual port.
        let port = match (args.ingress, args.https_port) {
            (IngressMode::Http, _) | (_, 443) => String::new(),
            (_, p) => format!(":{p}"),
        };
        cfg.github = Some(kn_server::github::GithubConfig::new(
            id.trim().into(),
            secret.into(),
            &format!("https://{domain}{port}"),
        ));
    }
    let tls = match args.ingress {
        IngressMode::None => None,
        IngressMode::Acme => Some(kn_server::ingress::Tls::Acme {
            email: args.acme_email.clone(),
            ca: args.acme_ca.clone(),
        }),
        IngressMode::Internal => Some(kn_server::ingress::Tls::Internal),
        IngressMode::Certs => Some(kn_server::ingress::Tls::Folder(absolute(
            args.certs_dir.clone().context("--ingress certs needs --certs-dir")?,
        )?)),
        IngressMode::Http => Some(kn_server::ingress::Tls::Http),
    };
    if args.ingress != IngressMode::Acme && (args.acme_email.is_some() || args.acme_ca.is_some()) {
        bail!("--acme-email and --acme-ca go with --ingress acme");
    }
    if args.ingress != IngressMode::Certs && args.certs_dir.is_some() {
        bail!("--certs-dir goes with --ingress certs");
    }
    if let Some(tls) = tls {
        let mut i = kn_server::ingress::IngressConfig::new(args.caddy_admin, tls);
        i.api_domain = args.api_domain;
        i.http_port = args.http_port;
        i.https_port = args.https_port;
        i.trusted_proxies = args.trusted_proxies;
        i.lan_ranges = args.lan_cidrs;
        i.infra_access = kn_proto::state::Access::parse(&args.infra_access).context("--infra-access")?;
        i.sync_interval = duration("--ingress-sync", &args.ingress_sync)?;
        if i.sync_interval.is_zero() {
            bail!("--ingress-sync must be at least 1s");
        }
        i.validate()?;
        cfg.ingress = Some(i);
    } else if args.api_domain.is_some() {
        bail!("--api-domain needs an --ingress");
    } else if !args.lan_cidrs.is_empty() || args.infra_access != "public" {
        bail!("--lan-cidr and --infra-access need an --ingress, which checks them");
    }
    if let Some(domain) = args.registry_domain {
        if cfg.ingress.is_none() {
            bail!("--registry-domain needs an --ingress, which serves the registry");
        }
        let mut r = kn_server::registry::RegistryConfig::new(domain);
        r.image = args.registry_image;
        r.listen = args.registry_listen;
        r.container = args.registry_container;
        r.docker = args.docker;
        r.grace = duration("--registry-grace", &args.registry_grace)?;
        r.gc_interval = duration("--registry-gc-interval", &args.registry_gc_interval)?;
        r.validate()?;
        cfg.registry = Some(r);
    }
    Ok((cfg, args.listen))
}

/// The releases the server offers older nodes: those in its release's `dist/` (which `kiwi-nest upgrade` fetched),
/// each checked against its `SHA256SUMS`, then its own binary for its own architecture.
fn releases() -> Vec<kn_server::upgrades::Offer> {
    let mut offers = Vec::new();
    if let Some(layout) = kn_install::Layout::running() {
        match kn_install::release::read_dist(&layout.dist(kn_proto::VERSION), kn_proto::VERSION) {
            Ok((files, problems)) => {
                for p in problems {
                    tracing::warn!(problem = p, "a release file isn't offered to nodes");
                }
                for f in files.into_values() {
                    if let Some(arch) = kn_install::release::linux_arch(&f.target) {
                        offers.push(kn_server::upgrades::Offer {
                            arch: arch.into(),
                            path: f.path,
                            sha256: f.sha256,
                            size: f.size,
                        });
                    }
                }
            }
            Err(e) => tracing::warn!(error = %e, "couldn't read this release's files for other machines"),
        }
    }
    let own = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .ok()
        .filter(|_| cfg!(target_os = "linux"))
        .and_then(|exe| {
            let (sha256, size) = kn_install::checksums::sha256_file(&exe).ok()?;
            let arch = kn_bundle::manifest::Arch::current()?.as_str().to_string();
            Some(kn_server::upgrades::Offer {
                arch,
                path: exe,
                sha256,
                size,
            })
        });
    offers.extend(own);
    offers
}

pub async fn node(global: &kn_cli::GlobalArgs, args: NodeArgs) -> anyhow::Result<crate::Exit> {
    match args.cmd {
        Some(NodeCommand::Join(j)) => return crate::install::node_join(global, *j).await.map(|()| crate::Exit::Done),
        Some(NodeCommand::Cluster(cmd)) => return kn_cli::node(global, cmd).await.map(|()| crate::Exit::Done),
        None => {}
    }
    let server = match (&global.server, args.standalone) {
        (Some(_), true) => bail!("a node is either --standalone or joined to a --server, not both"),
        (None, false) => bail!(
            "run `kiwi-nest node --server URL --join-token TOKEN` to join a server, or `kiwi-nest node \
             --standalone`"
        ),
        (s, _) => s.clone(),
    };
    let state_dir = absolute(args.state_dir)?;
    let mut cfg = kn_node::NodeConfig::new(state_dir);
    if let Some(v) = args.volumes_dir {
        cfg.volumes_dir = absolute(v)?;
    }
    cfg.project_prefix = args.project_prefix;
    cfg.ports = parse_ports(&args.ports)?;
    cfg.allowed_host_paths = args
        .allow_host_paths
        .into_iter()
        .map(absolute)
        .collect::<Result<_, _>>()?;
    cfg.docker = args.docker;
    cfg.up_timeout = duration("--up-timeout", &args.up_timeout)?;
    cfg.start_timeout = duration("--start-timeout", &args.start_timeout)?;
    cfg.start_cooldown = duration("--start-cooldown", &args.start_cooldown)?;
    cfg.image_grace = duration("--image-grace", &args.image_grace)?;
    cfg.prune_interval = duration("--prune-interval", &args.prune_interval)?;
    cfg.usage_interval = duration("--usage-interval", &args.usage_interval)?;
    let Some(server) = server else {
        cfg.backup_targets = args.backup_targets.map(absolute).transpose()?;
        if args.ingress_listen.is_some() {
            bail!("a standalone node has no ingress, so no --ingress-listen");
        }
        return kn_node::run_standalone(cfg, args.listen, args.gateway_listen, args.internal_listen)
            .await
            .map(|()| crate::Exit::Done);
    };
    if args.backup_targets.is_some() {
        bail!("a node joined to a server uses the server's backup targets; give --backup-targets to the server");
    }
    let mut agent = kn_node::agent::AgentConfig::new(server, args.name.unwrap_or_else(host_name));
    // Running from an installed release, it can upgrade itself.
    agent.installed = kn_install::Layout::running();
    agent.join_token = args.join_token;
    agent.ca_certs = global.read_ca_cert()?;
    for l in &args.labels {
        let (k, v) = l
            .split_once('=')
            .with_context(|| format!("a label is KEY=VALUE, not {l}"))?;
        agent.labels.insert(k.trim().to_string(), v.trim().to_string());
    }
    match kn_node::run_agent(
        cfg,
        agent,
        args.gateway_listen,
        args.ingress_listen,
        args.internal_listen,
    )
    .await?
    {
        kn_node::agent::Stopped::Asked => Ok(crate::Exit::Done),
        kn_node::agent::Stopped::Restart(binary) => Ok(crate::Exit::Exec(binary)),
    }
}
