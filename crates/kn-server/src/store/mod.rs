//! The server's SQLite database, on a thread of its own.
//!
//! Every query runs on one dedicated thread, which owns the connection: [`Store::call`] sends it a closure and awaits
//! the result. So the async tasks never block on SQLite, and the database's work is serialized: a transaction that
//! checks a name and then claims it can't race another one.
//!
//! The schema is built by numbered migrations ([`MIGRATIONS`]), recorded in `PRAGMA user_version`; each runs in a
//! transaction of its own, once, with foreign keys checked at its end (so one may rebuild a table). A database from a
//! newer kiwi-nest is refused.
//!
//! The database runs in WAL mode with `synchronous = FULL`, so a change the server has answered for survives a
//! crash or a power cut.
//!
//! - [`tokens`]: admin, deploy, join and node tokens, by hash.
//! - [`nodes`]: nodes, their facts and their last reports.
//! - [`apps`]: apps and shared volumes, the desired state of each node, and whether a change is done.
//! - [`nests`]: which nest each app and shared volume is in, and the node each nest is pinned to.
//! - [`commands`]: one-off commands for nodes, kept as each app's history.
//! - [`registry`]: what the image registry's garbage collection needs: the images apps use, pushes and releases.
//! - [`users`]: the web UI's users and their sessions.

pub mod apps;
pub mod commands;
pub mod nests;
pub mod nodes;
pub mod registry;
pub mod tokens;
pub mod users;

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use rusqlite::Connection;
use tokio::sync::oneshot;

use crate::error::{Error, Result};

/// One step of the schema: SQL, then (optionally) code that fills in what SQL can't, in the same transaction.
pub struct Migration {
    pub sql: &'static str,
    pub then: Option<fn(&Connection) -> anyhow::Result<()>>,
}

/// The migrations, in order. Never change one that has shipped; add another.
pub const MIGRATIONS: &[Migration] = &[
    // 1: tokens, nodes, bundles, apps, shared volumes and commands.
    Migration {
        sql: MIGRATION_1,
        then: None,
    },
    // 2: nests; nodes can be cordoned, labelled and forgotten (kept as a tombstone, so their names are unique only
    // among the nodes that aren't forgotten); apps record whether they idle out.
    Migration {
        sql: MIGRATION_2,
        then: Some(nests::backfill),
    },
    // 3: each app's basic-auth users, for the ingress, and each node's ingress token.
    Migration {
        sql: MIGRATION_3,
        then: None,
    },
    // 4: backups: whether scheduled backups include an app, and the backup an app or volume was restored from.
    Migration {
        sql: MIGRATION_4,
        then: None,
    },
    // 5: the image registry: each app's images, when images were released and tags pushed, and each node's
    // registry credential.
    Migration {
        sql: MIGRATION_5,
        then: None,
    },
    // 6: the web UI: its users and their sessions; commands record what they act on and who asked, for each app's
    // history.
    Migration {
        sql: MIGRATION_6,
        then: Some(commands::backfill),
    },
    // 7: commands record their action's kind, so each app's history leaves inspects out by its index.
    Migration {
        sql: MIGRATION_7,
        then: None,
    },
    // 8: who the ingress serves each app to (`x-kiwi-nest.access`). Bundles from before couldn't say, so they're
    // public.
    Migration {
        sql: MIGRATION_8,
        then: None,
    },
    // 9: the GitHub account each of the web UI's users may log in with.
    Migration {
        sql: MIGRATION_9,
        then: None,
    },
];

const MIGRATION_1: &str = r#"
    CREATE TABLE nodes (
        id INTEGER PRIMARY KEY,
        name TEXT NOT NULL UNIQUE,
        -- Bumped by every change to the node's desired state.
        seq INTEGER NOT NULL DEFAULT 0,
        facts TEXT,
        report TEXT,
        joined_at INTEGER NOT NULL,
        last_seen INTEGER
    );
    CREATE TABLE tokens (
        id INTEGER PRIMARY KEY,
        kind TEXT NOT NULL CHECK (kind IN ('admin', 'deploy', 'join', 'node')),
        -- SHA-256 of the token, in hex. The token itself is never stored.
        hash TEXT NOT NULL UNIQUE,
        name TEXT NOT NULL DEFAULT '',
        patterns TEXT NOT NULL DEFAULT '[]',
        from_patterns TEXT NOT NULL DEFAULT '[]',
        node_id INTEGER REFERENCES nodes (id),
        created_at INTEGER NOT NULL,
        used_at INTEGER,
        revoked_at INTEGER
    );
    CREATE TABLE bundles (
        digest TEXT PRIMARY KEY,
        size INTEGER NOT NULL,
        created_at INTEGER NOT NULL
    );
    CREATE TABLE apps (
        name TEXT PRIMARY KEY,
        -- `deleting` until the node has deleted it; `deleted` rows keep the name's generations increasing.
        state TEXT NOT NULL CHECK (state IN ('active', 'deleting', 'deleted')),
        node_id INTEGER REFERENCES nodes (id),
        -- Reserved across the cluster; released (NULL) once the app is deleted.
        domain TEXT UNIQUE,
        generation INTEGER NOT NULL,
        -- The node's sequence number when this last changed.
        seq INTEGER NOT NULL,
        bundle_digest TEXT REFERENCES bundles (digest),
        from_app TEXT,
        shared TEXT NOT NULL DEFAULT '[]',
        memory_bytes INTEGER NOT NULL DEFAULT 0,
        keep_data INTEGER NOT NULL DEFAULT 0,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
    );
    CREATE INDEX apps_by_node ON apps (node_id, seq);
    CREATE TABLE volumes (
        name TEXT PRIMARY KEY,
        state TEXT NOT NULL CHECK (state IN ('active', 'deleting', 'deleted')),
        node_id INTEGER REFERENCES nodes (id),
        generation INTEGER NOT NULL,
        seq INTEGER NOT NULL,
        data_digest TEXT REFERENCES bundles (digest),
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
    );
    CREATE INDEX volumes_by_node ON volumes (node_id, seq);
    CREATE TABLE commands (
        id INTEGER PRIMARY KEY,
        node_id INTEGER NOT NULL REFERENCES nodes (id),
        action TEXT NOT NULL,
        state TEXT NOT NULL CHECK (state IN ('pending', 'delivered', 'done', 'cancelled', 'lost')),
        result TEXT,
        created_at INTEGER NOT NULL,
        delivered_at INTEGER,
        finished_at INTEGER
    );
    CREATE INDEX commands_by_node ON commands (node_id, state);
    "#;

const MIGRATION_2: &str = r#"
    CREATE TABLE nodes_new (
        id INTEGER PRIMARY KEY,
        name TEXT NOT NULL,
        seq INTEGER NOT NULL DEFAULT 0,
        facts TEXT,
        report TEXT,
        joined_at INTEGER NOT NULL,
        last_seen INTEGER,
        -- Cordoned nodes get no new nests.
        cordoned INTEGER NOT NULL DEFAULT 0,
        -- Labels set with `node label`, as a JSON object; they win over the node's own.
        labels TEXT NOT NULL DEFAULT '{}',
        -- Set by `node forget`. The row stays, as does its token's, so the node can be told it was forgotten.
        forgotten_at INTEGER
    );
    INSERT INTO nodes_new (id, name, seq, facts, report, joined_at, last_seen)
        SELECT id, name, seq, facts, report, joined_at, last_seen FROM nodes;
    DROP TABLE nodes;
    ALTER TABLE nodes_new RENAME TO nodes;
    CREATE UNIQUE INDEX nodes_by_name ON nodes (name) WHERE forgotten_at IS NULL;
    CREATE TABLE nests (
        name TEXT PRIMARY KEY,
        -- Where it's pinned. A nest with no apps or volumes left in it is gone, and is placed again when used.
        node_id INTEGER NOT NULL REFERENCES nodes (id),
        -- Why that node was chosen.
        placement TEXT NOT NULL DEFAULT '',
        created_at INTEGER NOT NULL
    );
    ALTER TABLE apps ADD COLUMN nest TEXT;
    -- How the app came to be in its nest, such as `through --from blog`.
    ALTER TABLE apps ADD COLUMN nest_via TEXT NOT NULL DEFAULT '';
    ALTER TABLE apps ADD COLUMN idle_timeout_secs INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE volumes ADD COLUMN nest TEXT;
    CREATE INDEX apps_by_nest ON apps (nest);
    CREATE INDEX volumes_by_nest ON volumes (nest);
    "#;

// 3: what the ingress needs: each app's basic-auth users, and each node's ingress token.
const MIGRATION_3: &str = r#"
    -- The users and bcrypt hashes from the app's bundle, as JSON. NULL for an app deployed before this migration
    -- until the server has read them from its bundle; the ingress doesn't route an app whose users aren't known.
    ALTER TABLE apps ADD COLUMN auth TEXT;
    -- The token the ingress adds to its requests to the node's gateway. Kept as it is, since the ingress's
    -- configuration needs it (unlike the node's own token, kept as a hash).
    ALTER TABLE nodes ADD COLUMN ingress_token TEXT;
    UPDATE nodes SET ingress_token = 'kni_' || lower(hex(randomblob(32)));
    "#;

// 4: backups: whether scheduled backups include an app, and the backup an app or volume was restored from.
const MIGRATION_4: &str = r#"
    ALTER TABLE apps ADD COLUMN backups INTEGER NOT NULL DEFAULT 1;
    -- `{"target": …, "key": …}`, given with `--restore`; the node only uses it on the app's first deploy.
    ALTER TABLE apps ADD COLUMN restore TEXT;
    ALTER TABLE volumes ADD COLUMN restore TEXT;
    "#;

// 5: what the registry's garbage collection needs.
const MIGRATION_5: &str = r#"
    -- The image references of the app's bundle, as JSON. NULL for an app deployed before this migration until the
    -- server has read them from its bundle; garbage collection deletes nothing while any app's images aren't known.
    ALTER TABLE apps ADD COLUMN images TEXT;
    -- When an app stopped using an image (redeployed with others, deleted, or its node forgotten).
    CREATE TABLE image_releases (
        reference TEXT PRIMARY KEY,
        released_at INTEGER NOT NULL
    );
    -- The registry's tags: when each was last pushed through the ingress, and the digest garbage collection last saw
    -- it at, with when it first saw it there.
    CREATE TABLE registry_tags (
        repository TEXT NOT NULL,
        tag TEXT NOT NULL,
        pushed_at INTEGER,
        digest TEXT,
        seen_at INTEGER,
        PRIMARY KEY (repository, tag)
    );
    CREATE TABLE registry_gc (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        -- Manifests were deleted or untagged since the registry's own garbage collection last ran.
        collect_pending INTEGER NOT NULL DEFAULT 0,
        updated_at INTEGER
    );
    -- SHA-256 of the node's read-only registry credential (`knr_…`).
    ALTER TABLE nodes ADD COLUMN registry_hash TEXT;
    CREATE INDEX nodes_by_registry_hash ON nodes (registry_hash);
    "#;

// 6: the web UI's users and sessions, and each command's target and caller.
const MIGRATION_6: &str = r#"
    CREATE TABLE users (
        id INTEGER PRIMARY KEY,
        name TEXT NOT NULL UNIQUE,
        -- Argon2id, as a PHC string.
        password_hash TEXT NOT NULL,
        created_at INTEGER NOT NULL,
        password_changed_at INTEGER NOT NULL,
        last_login_at INTEGER
    );
    CREATE TABLE sessions (
        -- SHA-256 of the session's token, in hex. The token itself is only in the browser's cookie.
        hash TEXT PRIMARY KEY,
        user_id INTEGER NOT NULL REFERENCES users (id),
        created_at INTEGER NOT NULL,
        last_used_at INTEGER NOT NULL
    );
    CREATE INDEX sessions_by_user ON sessions (user_id);
    -- What a command acts on (`app` or `volume`, and its name), and who asked: `user NAME`, `token NAME` or
    -- `schedule`. Filled in for earlier commands from their actions, with an empty caller.
    ALTER TABLE commands ADD COLUMN target_kind TEXT;
    ALTER TABLE commands ADD COLUMN target TEXT;
    ALTER TABLE commands ADD COLUMN caller TEXT NOT NULL DEFAULT '';
    CREATE INDEX commands_by_target ON commands (target_kind, target, id);
    "#;

// 7: each command's action kind, and each app's history indexed without inspects.
const MIGRATION_7: &str = r#"
    -- The action's `kind` (`inspect`, `logs`, `suspend`, …). NULL for an action that isn't JSON.
    ALTER TABLE commands ADD COLUMN action_kind TEXT;
    UPDATE commands SET action_kind = json_extract(action, '$.kind') WHERE json_valid(action);
    -- Inspects are most of the commands (the web UI inspects an open app now and then) and in no history, so
    -- they're left out of the index the history reads.
    DROP INDEX commands_by_target;
    CREATE INDEX commands_history ON commands (target_kind, target, id) WHERE action_kind IS NOT 'inspect';
    "#;

const MIGRATION_8: &str = r#"
    ALTER TABLE apps ADD COLUMN access TEXT NOT NULL DEFAULT 'public';
    "#;

const MIGRATION_9: &str = r#"
    -- GitHub's numeric ID, which never changes hands, and the login it had when it was linked, to show.
    ALTER TABLE users ADD COLUMN github_id INTEGER;
    ALTER TABLE users ADD COLUMN github_login TEXT;
    CREATE UNIQUE INDEX users_by_github ON users (github_id) WHERE github_id IS NOT NULL;
    "#;

type Job = Box<dyn FnOnce(&mut Connection) + Send>;

/// The database, owned by its thread.
#[derive(Clone)]
pub struct Store {
    tx: std::sync::mpsc::Sender<Job>,
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

pub fn rfc3339(secs: u64) -> String {
    humantime::format_rfc3339_seconds(UNIX_EPOCH + Duration::from_secs(secs)).to_string()
}

impl Store {
    /// Opens (or creates) the database and brings its schema up to date.
    pub fn open(path: &Path) -> anyhow::Result<Store> {
        let mut conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        conn.busy_timeout(Duration::from_secs(10))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        migrate(&mut conn).with_context(|| format!("migrating {}", path.display()))?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let (tx, rx) = std::sync::mpsc::channel::<Job>();
        std::thread::Builder::new().name("kn-store".into()).spawn(move || {
            for job in rx {
                // A panicking query fails its own call (its reply is dropped), not the store.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(&mut conn)));
            }
        })?;
        Ok(Store { tx })
    }

    /// Runs `f` on the database's thread.
    pub async fn call<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(Box::new(move |c| {
                let _ = tx.send(f(c));
            }))
            .map_err(|_| Error::Internal(anyhow::anyhow!("the database thread stopped")))?;
        rx.await
            .map_err(|_| Error::Internal(anyhow::anyhow!("a database query failed")))?
    }
}

/// Runs the migrations the database hasn't had yet, with foreign keys off (SQLite only changes that outside a
/// transaction) and checked at the end of each.
pub fn migrate(conn: &mut Connection) -> anyhow::Result<()> {
    conn.pragma_update(None, "foreign_keys", "OFF")?;
    let have: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    let have = usize::try_from(have).unwrap_or(0);
    if have > MIGRATIONS.len() {
        anyhow::bail!(
            "the database is at version {have}, from a newer kiwi-nest (this one knows {})",
            MIGRATIONS.len()
        );
    }
    for (i, m) in MIGRATIONS.iter().enumerate().skip(have) {
        let tx = conn.transaction()?;
        tx.execute_batch(m.sql)
            .with_context(|| format!("migration {}", i + 1))?;
        if let Some(then) = m.then {
            then(&tx).with_context(|| format!("migration {}", i + 1))?;
        }
        let broken: i64 = tx.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| r.get(0))?;
        if broken > 0 {
            anyhow::bail!("migration {} left {broken} broken foreign key(s)", i + 1);
        }
        tx.pragma_update(None, "user_version", (i + 1) as i64)?;
        tx.commit()?;
        tracing::info!(version = i + 1, "migrated the database");
    }
    Ok(())
}

/// Parses a JSON column, or the default if it's NULL.
pub(crate) fn json<T: serde::de::DeserializeOwned + Default>(s: Option<String>) -> Result<T> {
    match s {
        Some(s) => Ok(serde_json::from_str(&s)?),
        None => Ok(T::default()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrations_run_once_and_refuse_newer_databases() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.sqlite");
        let mut conn = Connection::open(&path).unwrap();
        migrate(&mut conn).unwrap();
        let v: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
        assert_eq!(v as usize, MIGRATIONS.len());
        // Again: nothing to do (a second CREATE TABLE would fail).
        migrate(&mut conn).unwrap();
        conn.pragma_update(None, "user_version", 99).unwrap();
        let err = migrate(&mut conn).unwrap_err().to_string();
        assert!(err.contains("newer kiwi-nest"), "{err}");
    }

    #[tokio::test]
    async fn calls_run_on_the_store_thread() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("db.sqlite")).unwrap();
        let name = store
            .call(|_| Ok(std::thread::current().name().map(str::to_string)))
            .await
            .unwrap();
        assert_eq!(name.as_deref(), Some("kn-store"));
        // A query that panics fails, and the store carries on.
        assert!(store.call(|_| -> Result<()> { panic!("boom") }).await.is_err());
        assert_eq!(store.call(|_| Ok(1)).await.unwrap(), 1);
    }
}
