//! The operator CLI's online commands: each is a call to the admin API,
//! over the admin socket (as the owner; root or the service's own user)
//! or over HTTP with an operator API token (`--url`, `--token`).

use std::io::{IsTerminal, Write};
use std::path::PathBuf;

use clap::Subcommand;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const NS: &str = "app.nearhorizon.locus";

/// How the CLI reaches a node.
pub enum Client {
    Socket(PathBuf),
    Http { url: String, token: String },
}

fn query_string(q: &[(String, String)]) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(q.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .finish()
}

/// A chunked HTTP/1.1 body, decoded.
fn dechunk(mut body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let Some(nl) = body.windows(2).position(|w| w == b"\r\n") else {
            return out;
        };
        let size = std::str::from_utf8(&body[..nl])
            .ok()
            .and_then(|s| usize::from_str_radix(s.split(';').next().unwrap_or("").trim(), 16).ok())
            .unwrap_or(0);
        body = &body[nl + 2..];
        if size == 0 || body.len() < size {
            return out;
        }
        out.extend_from_slice(&body[..size]);
        body = body.get(size + 2..).unwrap_or(&[]);
    }
}

impl Client {
    /// Calls `nsid`: a query (GET with `query`) or, with a body, a
    /// procedure (POST). Returns the JSON answer, or the error's message.
    pub async fn call(
        &self,
        nsid: &str,
        query: &[(String, String)],
        body: Option<Value>,
    ) -> Result<Value, String> {
        let (status, bytes) = self.call_raw(nsid, query, body).await?;
        let v = answer_json(&bytes);
        if (200..300).contains(&status) {
            Ok(v)
        } else {
            Err(answer_error(status, &v))
        }
    }

    /// Calls `nsid` and returns the answer's status and bytes as they are.
    pub async fn call_raw(
        &self,
        nsid: &str,
        query: &[(String, String)],
        body: Option<Value>,
    ) -> Result<(u16, Vec<u8>), String> {
        let body = body.map(|b| (b.to_string().into_bytes(), "application/json"));
        self.send(nsid, query, body).await
    }

    /// Calls `nsid` as a procedure with a raw body of `content_type`.
    pub async fn call_bytes(
        &self,
        nsid: &str,
        bytes: Vec<u8>,
        content_type: &'static str,
    ) -> Result<Value, String> {
        let (status, out) = self.send(nsid, &[], Some((bytes, content_type))).await?;
        let v = answer_json(&out);
        if (200..300).contains(&status) {
            Ok(v)
        } else {
            Err(answer_error(status, &v))
        }
    }

    async fn send(
        &self,
        nsid: &str,
        query: &[(String, String)],
        body: Option<(Vec<u8>, &'static str)>,
    ) -> Result<(u16, Vec<u8>), String> {
        let path = if query.is_empty() {
            format!("/xrpc/{nsid}")
        } else {
            format!("/xrpc/{nsid}?{}", query_string(query))
        };
        let (status, bytes) = match self {
            Self::Http { url, token } => {
                let client = reqwest::Client::new();
                let url = format!("{}{path}", url.trim_end_matches('/'));
                let req = match body {
                    Some((b, ct)) => client
                        .post(url)
                        .header(reqwest::header::CONTENT_TYPE, ct)
                        .body(b),
                    None => client.get(url),
                };
                let res = req
                    .bearer_auth(token)
                    .send()
                    .await
                    .map_err(|e| e.to_string())?;
                let status = res.status().as_u16();
                (
                    status,
                    res.bytes().await.map_err(|e| e.to_string())?.to_vec(),
                )
            }
            Self::Socket(sock) => {
                let mut stream = tokio::net::UnixStream::connect(sock)
                    .await
                    .map_err(|e| format!("can't reach the admin socket {}: {e} (is a node running? or use --url and --token)", sock.display()))?;
                let (method, payload, ct) = match body {
                    Some((b, ct)) => ("POST", b, ct),
                    None => ("GET", Vec::new(), "application/json"),
                };
                let head = format!(
                    "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: {ct}\r\nContent-Length: {}\r\n\r\n",
                    payload.len()
                );
                stream
                    .write_all(head.as_bytes())
                    .await
                    .map_err(|e| e.to_string())?;
                stream
                    .write_all(&payload)
                    .await
                    .map_err(|e| e.to_string())?;
                let mut raw = Vec::new();
                stream
                    .read_to_end(&mut raw)
                    .await
                    .map_err(|e| e.to_string())?;
                let split = raw
                    .windows(4)
                    .position(|w| w == b"\r\n\r\n")
                    .ok_or("a broken answer from the socket")?;
                let headers = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
                let status = headers
                    .split_whitespace()
                    .nth(1)
                    .and_then(|s| s.parse::<u16>().ok())
                    .ok_or("a broken answer from the socket")?;
                let body = &raw[split + 4..];
                let body = if headers.contains("transfer-encoding: chunked") {
                    dechunk(body)
                } else {
                    body.to_vec()
                };
                (status, body)
            }
        };
        Ok((status, bytes))
    }
}

fn answer_json(bytes: &[u8]) -> Value {
    if bytes.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(bytes).into_owned()))
    }
}

fn answer_error(status: u16, v: &Value) -> String {
    match (v["error"].as_str(), v["message"].as_str()) {
        (Some(e), Some(m)) => format!("{e}: {m}"),
        (_, Some(m)) => m.to_owned(),
        _ => format!("HTTP {status}: {v}"),
    }
}

#[derive(Subcommand)]
pub enum AccountCmd {
    /// Accounts by handle, email or DID (or their start).
    List {
        query: Option<String>,
    },
    /// One account and its takedown status.
    Show {
        did: String,
    },
    /// A new account (the password is asked for).
    Create {
        handle: String,
        email: String,
    },
    /// Deletes an account and everything it holds.
    Delete {
        did: String,
        #[arg(long)]
        yes: bool,
    },
    Takedown {
        did: String,
        #[arg(long = "ref")]
        reference: Option<String>,
    },
    Untakedown {
        did: String,
    },
    /// Suspends the account until a time: no sign-in, writes or public
    /// reads until then, when it lifts by itself.
    Suspend {
        did: String,
        /// How many days it lasts.
        #[arg(long, conflicts_with = "until", required_unless_present = "until")]
        days: Option<i64>,
        /// When it lifts (RFC 3339, e.g. 2026-12-01T00:00:00Z).
        #[arg(long)]
        until: Option<String>,
        /// A note for the audit log and the console.
        #[arg(long)]
        note: Option<String>,
    },
    /// Lifts a suspension now.
    Unsuspend {
        did: String,
    },
    /// A new password (asked for); every sign-in of the account ends.
    ResetPassword {
        did: String,
    },
    SetHandle {
        did: String,
        handle: String,
    },
    SetEmail {
        did: String,
        email: String,
    },
    /// Blocks or allows private posts for the account here.
    PrivateTier {
        did: String,
        state: BlockState,
    },
    /// The account's latest import.
    ImportStatus {
        did: String,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum BlockState {
    Block,
    Unblock,
}

#[derive(Subcommand)]
pub enum InviteCmd {
    Create {
        #[arg(long, default_value_t = 1)]
        count: i64,
        #[arg(long, default_value_t = 1)]
        uses: i64,
    },
    List {
        #[arg(long)]
        by_usage: bool,
    },
    Disable {
        code: String,
    },
}

#[derive(Subcommand)]
pub enum SettingsCmd {
    /// One setting, or every one.
    Get {
        key: Option<String>,
    },
    /// A value as JSON (`true`, `30`, `["a"]`), or plain text.
    Set {
        key: String,
        value: String,
        /// Allow a plain http:// URL for this endpoint (a LAN AppView, a
        /// local PLC).
        #[arg(long)]
        allow_insecure_http: bool,
    },
    List,
    /// Every setting as one JSON object.
    Export,
    /// Sets every setting in a JSON object (as `export` writes).
    Import {
        file: PathBuf,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
pub enum CairnCmd {
    /// Lets a cairn labeler create its account here without an invite code.
    Add {
        /// The labeler's DID.
        did: String,
        /// How many accounts it may create here.
        #[arg(long, default_value_t = locus_http::labeler_access::DEFAULT_CAP)]
        max_accounts: i64,
        /// The did:key its requests must be signed with (the key the
        /// cairn shows for this PDS).
        #[arg(long)]
        key: Option<String>,
    },
    /// Changes how many accounts a cairn labeler may create here.
    SetCap { did: String, max_accounts: i64 },
    /// Pins the did:key a cairn's requests must be signed with, replacing
    /// any earlier one.
    SetKey { did: String, key: String },
    /// Locks an account a cairn created to that cairn: no sign-in of any
    /// kind, and every session ends.
    Manage { account: String },
    /// Unlocks a managed account (set a password for it afterwards).
    Release { account: String },
    /// The registered cairn labelers, their caps and keys.
    List,
    /// Stops a cairn labeler from creating accounts here.
    Remove { did: String },
}

#[derive(Subcommand)]
pub enum UmbraeCmd {
    /// The communities this PDS keeps as an Umbrae app (setting umbrae.app).
    #[command(subcommand)]
    Community(CommunityCmd),
}

#[derive(Subcommand)]
pub enum CommunityCmd {
    /// Every community, with its members and moderators.
    List,
    /// Creates a community, or changes the fields given.
    Put {
        /// Its key: lowercase letters, digits and hyphens.
        key: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        description: Option<String>,
        /// open, request or invite.
        #[arg(long)]
        join: Option<String>,
        /// The role members join with: reader or writer.
        #[arg(long)]
        role: Option<String>,
        /// Shown to anyone the app admits (otherwise members only).
        #[arg(long)]
        listed: Option<bool>,
        /// The community's labeler's DID ("" to clear it).
        #[arg(long)]
        labeler: Option<String>,
    },
    /// Makes an account a member (reader or writer, and optionally a
    /// moderator), or takes it out with `none`.
    Member {
        key: String,
        did: String,
        role: String,
        #[arg(long)]
        moderator: bool,
    },
}

#[derive(Subcommand)]
pub enum OperatorCmd {
    /// A new operator (the password is asked for).
    Add {
        username: String,
        #[arg(long, default_value = "viewer")]
        role: String,
    },
    /// Disables an operator.
    Remove {
        username: String,
        #[arg(long)]
        yes: bool,
    },
    List,
    ResetPassword {
        username: String,
    },
    SetRole {
        username: String,
        role: String,
    },
}

#[derive(Subcommand)]
pub enum ModerationCmd {
    /// A DID, an at:// URI, or a DID with --blob.
    Status {
        subject: String,
        #[arg(long)]
        blob: Option<String>,
    },
    Takedown {
        subject: String,
        #[arg(long)]
        blob: Option<String>,
        #[arg(long = "ref")]
        reference: Option<String>,
    },
    Restore {
        subject: String,
        #[arg(long)]
        blob: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum RepoCmd {
    /// A new tree and commit from the record index (the reference's
    /// rebuild-repo), applied as an import.
    Rebuild { did: String },
}

#[derive(Subcommand)]
pub enum SequencerCmd {
    /// Replays the retained event log onto repositories (the reference's
    /// sequencer-recovery); accounts it can't recover are listed for
    /// `repair repos --from-sequencer`.
    Recover {
        #[arg(long)]
        did: Option<String>,
        /// Start after this seq.
        #[arg(long, default_value_t = 0)]
        since: i64,
    },
}

#[derive(Subcommand)]
pub enum RepairCmd {
    /// The record index rebuilt from the repository's tree.
    Repo { did: String },
    /// The accounts `sequencer recover` couldn't recover: the event log's
    /// record changes into the index, then a rebuild.
    Repos {
        #[arg(long, required = true)]
        from_sequencer: bool,
    },
    /// The PLC document set back to the handle, this PDS and the held
    /// signing key, then `#identity`.
    Identity { did: String },
    /// Tombstones the did:plc of an account that's already gone (as
    /// `accounts.tombstone_plc_on_delete` does at deletion). Permanent.
    Tombstone {
        did: String,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
pub enum ShardCmd {
    /// Adds (or re-adds) a shard: probes it, checks its admin password,
    /// and on a locus shard installs a fresh callback token.
    Add {
        /// The shard's URL.
        #[arg(value_name = "URL")]
        shard_url: String,
        /// The shard's admin password, from a file (or `-` for stdin).
        #[arg(long)]
        admin_password_file: PathBuf,
        /// Its name here (default: its hostname).
        #[arg(long)]
        name: Option<String>,
        /// Its placement weight (default 1).
        #[arg(long)]
        weight: Option<i64>,
        /// Record a listed locus shard that now answers as non-locus.
        #[arg(long)]
        confirm_non_locus: bool,
    },
    /// The shards, their accounts, weights and kind.
    List,
    /// A shard's placement weight (0: no new accounts).
    Weight { name: String, weight: i64 },
    /// Stops placing new accounts on a shard (`--undo` resumes).
    Drain {
        name: String,
        #[arg(long)]
        undo: bool,
    },
}

#[derive(Subcommand)]
pub enum CrawlCmd {
    /// Asks every relay to crawl now.
    Request,
}

#[derive(Subcommand)]
pub enum JobsCmd {
    List,
    /// Runs a job now (its holder restarts it within seconds).
    Run {
        name: String,
    },
    /// Pauses a job (`--resume` resumes it).
    Pause {
        name: String,
        #[arg(long)]
        resume: bool,
    },
}

#[derive(Subcommand)]
pub enum KeysCmd {
    /// The held keys, the last key backup, and how accounts' documents
    /// list the PLC rotation keys.
    Show,
    /// An encrypted backup of every key (the passphrase is asked for).
    Backup {
        /// Where to write it (created, mode 0600; never overwritten).
        #[arg(long)]
        out: PathBuf,
        /// Read the passphrase from this file (or `-` for stdin) instead of
        /// asking, e.g. for scheduled backups.
        #[arg(long)]
        passphrase_file: Option<PathBuf>,
    },
    #[command(subcommand)]
    Set(KeysSetCmd),
    /// A new key for the service's own DID document.
    RotateServiceKey {
        #[arg(long)]
        yes: bool,
    },
    /// Entryway role: a new token key. Locus shards get it at once;
    /// signing switches once every shard has it (`--confirm <shard>` for a
    /// non-locus shard updated by hand).
    RotateEntrywayKey {
        #[arg(long, value_name = "SHARD")]
        confirm: Option<String>,
        #[arg(long)]
        yes: bool,
    },
    /// The reference's rotate-keys: points each account's PLC document at
    /// the signing key stored here, then announces #identity and a fresh
    /// commit's #sync.
    RotateAccount {
        dids: Vec<String>,
        /// A file of DIDs, one per line (did:plc ones are used).
        #[arg(long)]
        file: Option<PathBuf>,
        /// Every account `sequencer recover` recovered.
        #[arg(long)]
        recovery: bool,
    },
    /// Reads a key backup: adds the PLC rotation keys this PDS lacks, and
    /// restores account signing keys their live DID documents list.
    Import {
        backup: PathBuf,
        #[arg(long)]
        passphrase_file: Option<PathBuf>,
        #[arg(long)]
        yes: bool,
    },
    /// Changes the master key's source (offline: stop every node first).
    /// Every secret is re-encrypted under the new key in one transaction.
    Rewrap {
        #[arg(long, value_enum)]
        to: RewrapTo,
        /// The new key file (`--to file`); a new path.
        #[arg(long)]
        path: Option<PathBuf>,
        /// Where to write the new key (`--to env`), to move into
        /// LOCUS_MASTER_KEY.
        #[arg(long)]
        out: Option<PathBuf>,
        /// The KMS key (`--to kms`).
        #[arg(long)]
        kms_key_id: Option<String>,
        /// Refused: this command can never be forced.
        #[arg(long, hide = true)]
        force: bool,
    },
    /// Forgets a secondary PLC rotation key no account's document still
    /// needs (each document that may list it is checked first).
    DropPlcKey {
        did_key: String,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub enum RewrapTo {
    File,
    Env,
    Kms,
}

#[derive(Subcommand)]
pub enum MigrateCmd {
    /// Moves every blob to another backend while the node keeps serving,
    /// then cuts over with a short pause.
    Blobs {
        #[arg(long, value_enum)]
        to: Option<crate::restore::BackendKind>,
        /// The disk store's root (`--to disk`; default the data dir).
        #[arg(long)]
        disk_root: Option<String>,
        /// Ends the running migration without cutting over.
        #[arg(long)]
        cancel: bool,
        /// Where the migration is.
        #[arg(long)]
        status: bool,
        /// Goes ahead without the objects missing from the source.
        #[arg(long)]
        accept_missing: bool,
    },
    /// Moves the PDS to a new hostname: `<new>` prepares it (reserved,
    /// checked), `--confirm` starts the migration, `--cancel` clears a
    /// prepared one, `--close` ends a running one after its window.
    Hostname {
        new: Option<String>,
        #[arg(long)]
        confirm: bool,
        #[arg(long)]
        cancel: bool,
        #[arg(long)]
        close: bool,
        #[arg(long)]
        status: bool,
        /// Dev mode only: confirm without the network pre-checks.
        #[arg(long, hide = true)]
        skip_checks: bool,
        #[arg(long)]
        yes: bool,
    },
    /// Copies this SQLite install into an empty Postgres database (offline).
    Storage {
        #[arg(long, value_parser = ["postgres"])]
        to: String,
        #[arg(long)]
        url: String,
        /// Run even while a node is running on this install (it keeps
        /// writing, so the copy may miss its latest writes).
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
pub enum BackupCmd {
    /// A backup of a SQLite install, made by the running node: the
    /// database, every object it names, and a key backup.
    Create {
        /// Read the key backup's passphrase from this file (or `-` for
        /// stdin) instead of asking.
        #[arg(long)]
        passphrase_file: Option<PathBuf>,
        /// No key backup (the database's secrets still need the master key).
        #[arg(long)]
        no_keys: bool,
        /// Wait until it's done.
        #[arg(long)]
        wait: bool,
    },
    /// Backups made, newest first.
    List,
    /// Restores a backup into an empty install (offline).
    Restore {
        dir: PathBuf,
        /// Where the objects go.
        #[arg(long, value_enum)]
        backend: crate::restore::BackendKind,
        /// The disk store's root (`--backend disk`; default the data dir).
        #[arg(long)]
        disk_root: Option<PathBuf>,
        /// Restore a backup that failed (objects may be missing).
        #[arg(long)]
        accept_failed: bool,
        #[arg(long)]
        seq_floor: Option<i64>,
        /// A fresh commit and #sync per active account.
        #[arg(long)]
        emit_sync: bool,
        /// Shard role: the entryway's current token verify key (a file,
        /// or `-` for stdin). Required there.
        #[arg(long)]
        entryway_verify_key: Option<PathBuf>,
        /// Shard role: the entryway's current PLC rotation key (a file,
        /// or `-`). Required there.
        #[arg(long)]
        entryway_plc_rotation_key: Option<PathBuf>,
        /// Refused: this command can never be forced.
        #[arg(long, hide = true)]
        force: bool,
    },
    /// After a Postgres point-in-time recovery, before any node starts
    /// (offline).
    PostRestore {
        #[arg(long, value_enum)]
        backend: Option<crate::restore::BackendKind>,
        #[arg(long)]
        disk_root: Option<PathBuf>,
        #[arg(long)]
        accept_missing_majority: bool,
        #[arg(long)]
        seq_floor: Option<i64>,
        #[arg(long)]
        emit_sync: bool,
        /// Shard role: the entryway's current token verify key (a file,
        /// or `-` for stdin). Required there.
        #[arg(long)]
        entryway_verify_key: Option<PathBuf>,
        /// Shard role: the entryway's current PLC rotation key (a file,
        /// or `-`). Required there.
        #[arg(long)]
        entryway_plc_rotation_key: Option<PathBuf>,
        /// Refused: this command can never be forced.
        #[arg(long, hide = true)]
        force: bool,
    },
}

#[derive(Subcommand)]
pub enum IdentityCmd {
    /// The reference's publish-identity: an #identity event for each DID.
    Publish {
        dids: Vec<String>,
        /// A file of DIDs, one per line.
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Puts each account's #atproto_kem key (used by spaces) in its DID
    /// document: a PLC operation signed with this PDS's rotation key, or
    /// the served document of a hosted did:web, then #identity. Accounts
    /// without a key get one. Those this PDS can't update are reported
    /// with the reason, and left out of later runs unless --retry.
    PublishKemKeys {
        /// Accounts per batch.
        #[arg(long, default_value_t = 10)]
        batch: i64,
        /// Pause between batches that published something, so PLC isn't
        /// flooded.
        #[arg(long, default_value_t = 5000)]
        interval_ms: u64,
        /// Try again the accounts recorded as unpublishable.
        #[arg(long)]
        retry: bool,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
pub enum KeysSetCmd {
    /// The secret legacy sessions are signed with (signs every legacy
    /// session out). Read from a file, or `-` for stdin.
    JwtSecret {
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        yes: bool,
    },
    /// The passphrase scheduled backups encrypt their key backup with.
    BackupPassphrase {
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        yes: bool,
    },
    /// The DPoP nonce secret (64 hex characters; clients retry once).
    DpopSecret {
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        yes: bool,
    },
    /// The hCaptcha secret web sign-up checks tokens with (with the
    /// `accounts.hcaptcha_site_key` setting).
    HcaptchaSecret {
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        yes: bool,
    },
    /// The key that lets a request skip rate limits (`x-ratelimit-bypass`).
    RateLimitBypassKey {
        #[arg(long, required_unless_present = "remove")]
        file: Option<PathBuf>,
        /// Remove it: no request can skip rate limits by header.
        #[arg(long, conflicts_with = "file")]
        remove: bool,
        #[arg(long)]
        yes: bool,
    },
    /// The bearer token that reads /metrics from any address.
    MetricsToken {
        #[arg(long, required_unless_present = "remove")]
        file: Option<PathBuf>,
        /// Remove it: only the allowed addresses read /metrics.
        #[arg(long, conflicts_with = "file")]
        remove: bool,
        #[arg(long)]
        yes: bool,
    },
    /// Shard role: the entryway's token verify key (K256, hex or
    /// did:key). The previous one stays accepted 2 hours unless
    /// --revoke-previous.
    EntrywayVerifyKey {
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        revoke_previous: bool,
        #[arg(long)]
        yes: bool,
    },
    /// Shard role: the entryway's PLC rotation key (genesis operations
    /// may be signed by it). Earlier ones stay accepted until a later
    /// --revoke-previous.
    EntrywayPlcRotationKey {
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        revoke_previous: bool,
        #[arg(long)]
        yes: bool,
    },
    /// Shard role: the admin token this shard uses toward the entryway.
    EntrywayAdminToken {
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        yes: bool,
    },
    /// A new PLC rotation key for the PDS. It's stored pending and becomes
    /// current once a key backup holds it (or with
    /// --acknowledge-no-backup); the previous key keeps signing for the
    /// accounts whose documents list it.
    PlcRotationKey {
        /// Generate the new key here.
        #[arg(long)]
        generate: bool,
        /// Read the private key (hex) from this file, or `-` for stdin.
        #[arg(long)]
        file: Option<PathBuf>,
        /// Or a secp256k1 key in KMS (ECC_SECG_P256K1), which signs there.
        #[arg(long)]
        kms_key_id: Option<String>,
        /// Make the pending key current without a key backup.
        #[arg(long)]
        acknowledge_no_backup: bool,
        /// Remove the pending key.
        #[arg(long)]
        discard_pending: bool,
        /// Entryway role: this shard was set to the pending key (`keys set
        /// entryway-plc-rotation-key` there).
        #[arg(long, value_name = "SHARD")]
        confirm: Option<String>,
        /// Entryway role: make the pending key current although some
        /// shards aren't confirmed (they refuse genesis ops signed with it).
        #[arg(long)]
        acknowledge_unconfirmed: bool,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
pub enum KryphocronCmd {
    RotateNow,
    Status,
    Audit {
        #[arg(long, default_value_t = 50)]
        limit: i64,
    },
}

/// The online commands.
#[derive(Subcommand)]
pub enum AdminCmd {
    /// Version, nodes, accounts and jobs.
    Status,
    #[command(subcommand)]
    Account(AccountCmd),
    #[command(subcommand)]
    Invite(InviteCmd),
    #[command(subcommand)]
    Settings(SettingsCmd),
    #[command(subcommand)]
    Operator(OperatorCmd),
    #[command(subcommand)]
    Moderation(ModerationCmd),
    /// Cairn labelers that may create their accounts here.
    #[command(subcommand)]
    Cairn(CairnCmd),
    /// Locus as an Umbrae app.
    #[command(subcommand)]
    Umbrae(UmbraeCmd),
    #[command(subcommand)]
    Crawl(CrawlCmd),
    #[command(subcommand)]
    Jobs(JobsCmd),
    #[command(subcommand)]
    Kryphocron(KryphocronCmd),
    #[command(subcommand)]
    Keys(KeysCmd),
    #[command(subcommand)]
    Identity(IdentityCmd),
    #[command(subcommand)]
    Backup(BackupCmd),
    #[command(subcommand)]
    Migrate(MigrateCmd),
    /// Entryway role: the shards behind it.
    #[command(subcommand)]
    Shard(ShardCmd),
    /// Repository tools.
    #[command(subcommand)]
    Repo(RepoCmd),
    /// Repair tools.
    #[command(subcommand)]
    Repair(RepairCmd),
    /// The event log.
    #[command(subcommand)]
    Sequencer(SequencerCmd),
    /// Any XRPC method: `key=value` query parameters, or `--body` JSON to
    /// call it as a procedure.
    Call {
        nsid: String,
        params: Vec<String>,
        #[arg(long)]
        body: Option<String>,
    },
}

fn q(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

fn print(v: &Value) {
    println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
}

fn secret(prompt: &str) -> Result<String, String> {
    let a = rpassword::prompt_password(format!("{prompt}: ")).map_err(|e| e.to_string())?;
    let b = rpassword::prompt_password("Again: ").map_err(|e| e.to_string())?;
    if a != b {
        return Err("The two differ.".into());
    }
    Ok(a)
}

/// The socket CLI's re-confirmation: a typed `yes` at a terminal.
fn confirm(what: &str, yes: bool) -> Result<(), String> {
    if yes {
        return Ok(());
    }
    if !std::io::stdin().is_terminal() {
        return Err(format!(
            "{what}: run it at a terminal to confirm, or pass --yes"
        ));
    }
    print!("{what}. Type yes to go on: ");
    std::io::stdout().flush().map_err(|e| e.to_string())?;
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    if line.trim() == "yes" {
        Ok(())
    } else {
        Err("Not confirmed.".into())
    }
}

fn subject(s: &str, blob: Option<&str>) -> Value {
    if s.starts_with("at://") {
        json!({"$type": "com.atproto.repo.strongRef", "uri": s, "cid": ""})
    } else if let Some(cid) = blob {
        json!({"$type": "com.atproto.admin.defs#repoBlobRef", "did": s, "cid": cid})
    } else {
        json!({"$type": "com.atproto.admin.defs#repoRef", "did": s})
    }
}

fn subject_query(s: &str, blob: Option<&str>) -> Vec<(String, String)> {
    if s.starts_with("at://") {
        q(&[("uri", s)])
    } else if let Some(cid) = blob {
        q(&[("did", s), ("blob", cid)])
    } else {
        q(&[("did", s)])
    }
}

async fn community(c: &Client, cmd: CommunityCmd) -> Result<(), String> {
    use locus_http::spaces::app_admin::{LIST_COMMUNITIES, PUT_COMMUNITY, SET_MEMBER};
    match cmd {
        CommunityCmd::List => {
            let v = c.call(LIST_COMMUNITIES, &[], None).await?;
            if v["enabled"] != true {
                println!("The Umbrae app is off (setting umbrae.app).");
            }
            let list = v["communities"].as_array().cloned().unwrap_or_default();
            if list.is_empty() {
                println!("No communities.");
            }
            for x in list {
                println!(
                    "{}  {}  ({}, {} by default{}; {} members; moderators: {})",
                    x["key"].as_str().unwrap_or_default(),
                    x["name"].as_str().unwrap_or_default(),
                    x["joinMode"].as_str().unwrap_or_default(),
                    x["defaultRole"].as_str().unwrap_or_default(),
                    if x["listed"] == true { ", listed" } else { "" },
                    x["members"],
                    x["moderators"]
                        .as_array()
                        .map(|m| m
                            .iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(", "))
                        .filter(|m| !m.is_empty())
                        .unwrap_or_else(|| "none".into()),
                );
            }
            Ok(())
        }
        CommunityCmd::Put {
            key,
            name,
            description,
            join,
            role,
            listed,
            labeler,
        } => {
            let mut body = json!({ "key": key });
            for (k, v) in [
                ("name", name),
                ("description", description),
                ("joinMode", join),
                ("defaultRole", role),
                ("labeler", labeler),
            ] {
                if let Some(v) = v {
                    body[k] = json!(v);
                }
            }
            if let Some(l) = listed {
                body["listed"] = json!(l);
            }
            let v = c.call(PUT_COMMUNITY, &[], Some(body)).await?;
            let verb = if v["created"] == true {
                "Created"
            } else {
                "Updated"
            };
            println!(
                "{verb} {} ({}). Its ref: {{app: {}, key: {}}}",
                v["community"]["key"].as_str().unwrap_or_default(),
                v["community"]["name"].as_str().unwrap_or_default(),
                v["community"]["app"].as_str().unwrap_or_default(),
                v["community"]["key"].as_str().unwrap_or_default(),
            );
            Ok(())
        }
        CommunityCmd::Member {
            key,
            did,
            role,
            moderator,
        } => {
            c.call(
                SET_MEMBER,
                &[],
                Some(json!({"key": key, "did": did, "role": role, "moderator": moderator})),
            )
            .await?;
            if role == "none" {
                println!("{did} is no longer in {key}.");
            } else {
                let m = if moderator { ", moderator" } else { "" };
                println!("{did} is a {role}{m} in {key}.");
            }
            Ok(())
        }
    }
}

async fn cairn(c: &Client, cmd: CairnCmd) -> Result<(), String> {
    use locus_http::labeler_access::{Entry, SETTING, format_entry, parse_entry, valid_key};
    let items: Vec<String> = settings(c)
        .await?
        .into_iter()
        .find(|(k, _)| k == SETTING)
        .and_then(|(_, v)| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let mut cairns: Vec<Entry> = items.iter().filter_map(|i| parse_entry(i)).collect();
    let save = |cairns: Vec<Entry>| async move {
        let value: Vec<String> = cairns.iter().map(format_entry).collect();
        c.call(
            &format!("{NS}.admin.setSetting"),
            &[],
            Some(json!({"key": SETTING, "value": value})),
        )
        .await
        .map(|_| ())
    };
    let checked = |did: &str, cap: i64| -> Result<String, String> {
        let did = did.trim();
        if parse_entry(did).is_none() {
            return Err(format!("{did} isn't a DID"));
        }
        if cap < 0 {
            return Err("The cap can't be negative".into());
        }
        Ok(did.to_owned())
    };
    let checked_key = |key: &str| -> Result<String, String> {
        let key = key.trim();
        if valid_key(key) {
            Ok(key.to_owned())
        } else {
            Err(format!("{key} isn't a secp256k1 or P-256 did:key"))
        }
    };
    match cmd {
        CairnCmd::List => {
            if cairns.is_empty() {
                println!("No cairn labelers are registered.");
            }
            for e in cairns {
                let key = e.key.as_deref().unwrap_or("no key pinned");
                println!("{}  (up to {} accounts; {key})", e.did, e.cap);
            }
            Ok(())
        }
        CairnCmd::Add {
            did,
            max_accounts,
            key,
        } => {
            let did = checked(&did, max_accounts)?;
            let key = key.as_deref().map(checked_key).transpose()?;
            if cairns.iter().any(|e| e.did == did) {
                return Err(format!(
                    "{did} is already registered; use set-cap or set-key to change it"
                ));
            }
            cairns.push(Entry {
                did: did.clone(),
                cap: max_accounts,
                key: key.clone(),
            });
            save(cairns).await?;
            println!("Registered {did}. It can create up to {max_accounts} labeler accounts here.");
            if key.is_none() {
                println!("No key is pinned yet: run set-key with the key the cairn shows.");
            }
            Ok(())
        }
        CairnCmd::SetCap { did, max_accounts } => {
            let did = checked(&did, max_accounts)?;
            let entry = cairns
                .iter_mut()
                .find(|e| e.did == did)
                .ok_or(format!("{did} isn't registered"))?;
            entry.cap = max_accounts;
            save(cairns).await?;
            println!("{did} can create up to {max_accounts} labeler accounts here.");
            Ok(())
        }
        CairnCmd::SetKey { did, key } => {
            let did = checked(&did, 0)?;
            let key = checked_key(&key)?;
            let entry = cairns
                .iter_mut()
                .find(|e| e.did == did)
                .ok_or(format!("{did} isn't registered"))?;
            entry.key = Some(key.clone());
            save(cairns).await?;
            println!("{did}'s requests must now be signed with {key}.");
            Ok(())
        }
        CairnCmd::Remove { did } => {
            let before = cairns.len();
            cairns.retain(|e| e.did != did.trim());
            if cairns.len() == before {
                return Err(format!("{did} isn't registered"));
            }
            save(cairns).await?;
            println!("Removed {did}. Accounts it manages stay locked until released.");
            Ok(())
        }
        CairnCmd::Manage { account } => {
            let v = c
                .call(
                    locus_http::labeler_access::MANAGE,
                    &[],
                    Some(json!({"did": account.trim()})),
                )
                .await?;
            println!(
                "{} is now managed by {}: no sign-in, and its sessions ended.",
                account.trim(),
                v["cairn"].as_str().unwrap_or("its cairn")
            );
            Ok(())
        }
        CairnCmd::Release { account } => {
            c.call(
                locus_http::labeler_access::RELEASE,
                &[],
                Some(json!({"did": account.trim()})),
            )
            .await?;
            println!(
                "Released {}. It has no password: set one with the console's reset-password.",
                account.trim()
            );
            Ok(())
        }
    }
}

/// Every setting's (key, value).
async fn settings(c: &Client) -> Result<Vec<(String, Value)>, String> {
    let all = c
        .call(&format!("{NS}.viewer.getSettings"), &[], None)
        .await?;
    Ok(all["settings"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|d| Some((d["key"].as_str()?.to_owned(), d["value"].clone())))
        .collect())
}

/// A setting's value from the command line: JSON, else plain text.
fn setting_value(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.to_owned()))
}

/// Re-auth for a key change: over the socket, a typed confirmation; over
/// HTTP, the operator's password and code.
fn reauth(c: &Client, what: &str, yes: bool) -> Result<Value, String> {
    match c {
        Client::Socket(_) => {
            confirm(what, yes)?;
            Ok(json!({}))
        }
        Client::Http { .. } => {
            let password = rpassword::prompt_password("Your operator password: ")
                .map_err(|e| e.to_string())?;
            print!("Your code (empty without a code app): ");
            std::io::stdout().flush().map_err(|e| e.to_string())?;
            let mut code = String::new();
            std::io::stdin()
                .read_line(&mut code)
                .map_err(|e| e.to_string())?;
            Ok(json!({"password": password, "code": code.trim()}))
        }
    }
}

fn merge(mut a: Value, b: Value) -> Value {
    if let (Some(a), Value::Object(b)) = (a.as_object_mut(), b) {
        a.extend(b);
    }
    a
}

/// A private key from a file or stdin (`-`), never the command line.
fn read_key(path: &std::path::Path) -> Result<zeroize::Zeroizing<String>, String> {
    let text = if path.as_os_str() == "-" {
        let mut t = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut t).map_err(|e| e.to_string())?;
        t
    } else {
        std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?
    };
    Ok(zeroize::Zeroizing::new(text.trim().to_owned()))
}

fn print_shard(v: &Value) {
    println!(
        "{}  {}  {}  {}  weight {}  {} accounts{}",
        v["name"].as_str().unwrap_or(""),
        v["url"].as_str().unwrap_or(""),
        v["did"].as_str().unwrap_or(""),
        if v["locus"].as_bool() == Some(true) {
            "locus"
        } else {
            "non-locus"
        },
        v["weight"],
        v["accounts"],
        if v["draining"].as_bool() == Some(true) {
            "  draining"
        } else {
            ""
        },
    );
}

/// Writes a new file only the owner can read; an existing one is refused.
fn write_private(path: &std::path::Path, bytes: &[u8]) -> Result<(), String> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    f.write_all(bytes)
        .and_then(|()| f.sync_all())
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// How long ago a time (ms since the epoch) was, roughly.
fn ago(at_ms: i64) -> String {
    let secs = (locus_core::time::now_ms() - at_ms).max(0) / 1000;
    match secs {
        0..60 => "just now".into(),
        60..3_600 => format!("{} minutes ago", secs / 60),
        3_600..86_400 => format!("{} hours ago", secs / 3_600),
        _ => format!("{} days ago", secs / 86_400),
    }
}

/// DIDs from the command line and a file (one per line).
fn dids_from(
    mut dids: Vec<String>,
    file: Option<&std::path::Path>,
    plc_only: bool,
) -> Result<Vec<String>, String> {
    if let Some(f) = file {
        let text = std::fs::read_to_string(f).map_err(|e| format!("{}: {e}", f.display()))?;
        dids.extend(
            text.lines()
                .map(str::trim)
                .filter(|l| {
                    if plc_only {
                        l.starts_with("did:plc:")
                    } else {
                        !l.is_empty()
                    }
                })
                .map(str::to_owned),
        );
    }
    if let Some(bad) = dids.iter().find(|d| !d.starts_with("did:")) {
        return Err(format!("{bad} isn't a DID"));
    }
    if dids.is_empty() {
        return Err("Give DIDs, or --file".into());
    }
    Ok(dids)
}

fn report_results(v: &Value) -> Result<(), String> {
    let mut failed = 0;
    for r in v["results"].as_array().cloned().unwrap_or_default() {
        let did = r["did"].as_str().unwrap_or("");
        if r["ok"] == json!(true) {
            let note = if r["plcUpdated"] == json!(true) {
                " (PLC document updated)"
            } else {
                ""
            };
            println!("{did}: done{note}");
        } else {
            failed += 1;
            println!("{did}: failed: {}", r["error"].as_str().unwrap_or("?"));
        }
    }
    if failed > 0 {
        Err(format!("{failed} failed"))
    } else {
        Ok(())
    }
}

async fn set_secret(
    c: &Client,
    name: &str,
    file: &std::path::Path,
    yes: bool,
    what: &str,
) -> Result<(), String> {
    let value = read_key(file)?;
    let body = merge(
        json!({"name": name, "value": *value}),
        reauth(c, what, yes)?,
    );
    let v = c
        .call(&format!("{NS}.owner.keys.setSecret"), &[], Some(body))
        .await?;
    println!(
        "{name} replaced (fingerprint {}). Every node picks it up within seconds.",
        v["fingerprint"].as_str().unwrap_or("")
    );
    Ok(())
}

/// A secret there may be none of: set from `file`, or removed (`None`).
async fn set_optional_secret(
    c: &Client,
    name: &str,
    file: Option<&std::path::Path>,
    yes: bool,
    what: &str,
) -> Result<(), String> {
    let Some(file) = file else {
        let body = merge(json!({"name": name, "value": ""}), reauth(c, what, yes)?);
        c.call(&format!("{NS}.owner.keys.setSecret"), &[], Some(body))
            .await?;
        println!("{name} removed. Every node picks it up within seconds.");
        return Ok(());
    };
    set_secret(c, name, file, yes, what).await
}

async fn set_entryway(
    c: &Client,
    name: &str,
    file: &std::path::Path,
    revoke_previous: bool,
    yes: bool,
    what: &str,
) -> Result<(), String> {
    let value = read_key(file)?;
    let body = merge(
        json!({"name": name, "value": *value, "revokePrevious": revoke_previous}),
        reauth(c, what, yes)?,
    );
    let v = c
        .call(&format!("{NS}.owner.keys.setSecret"), &[], Some(body))
        .await?;
    println!(
        "{name} set (fingerprint {}). Every node picks it up within seconds.",
        v["fingerprint"].as_str().unwrap_or("")
    );
    if let Some(list) = v["accepted"].as_array() {
        for k in list {
            println!("  accepted: {}", k.as_str().unwrap_or(""));
        }
    } else if let Some(k) = v["accepted"].as_str() {
        println!("  accepted: {k}");
    }
    Ok(())
}

async fn keys(c: &Client, k: KeysCmd) -> Result<(), String> {
    let lx = |m: &str| format!("{NS}.{m}");
    match k {
        KeysCmd::Show => {
            let v = c.call(&lx("owner.keys.show"), &[], None).await?;
            println!(
                "master key   {} ({})",
                v["masterKey"]["id"].as_str().unwrap_or(""),
                v["masterKey"]["source"].as_str().unwrap_or("")
            );
            println!("service key  {}", v["serviceKey"].as_str().unwrap_or(""));
            if let Some(k) = v["entrywayTokenKey"].as_object() {
                println!(
                    "token key    {} (hex {})",
                    k["didKey"].as_str().unwrap_or(""),
                    k["hex"].as_str().unwrap_or("")
                );
            }
            if let Some(e) = v["entryway"].as_object() {
                println!(
                    "entryway     {} ({})",
                    e["url"].as_str().unwrap_or(""),
                    e["did"].as_str().unwrap_or("")
                );
                for k in e["verifyKeys"].as_array().into_iter().flatten() {
                    println!("  verify key        {}", k.as_str().unwrap_or(""));
                }
                for k in e["plcRotationKeys"].as_array().into_iter().flatten() {
                    println!("  PLC rotation key  {}", k.as_str().unwrap_or(""));
                }
            }
            for r in v["plcRotationKeys"].as_array().cloned().unwrap_or_default() {
                let note = if r["inLastBackup"] == json!(false) {
                    "  (not in a key backup yet)"
                } else {
                    ""
                };
                println!(
                    "PLC key      {} {}{note}",
                    r["didKey"].as_str().unwrap_or(""),
                    r["role"].as_str().unwrap_or("")
                );
            }
            match v["lastBackup"]["at"].as_i64() {
                Some(at) => println!(
                    "last backup  {} by {}",
                    ago(at),
                    v["lastBackup"]["by"].as_str().unwrap_or("?")
                ),
                None => println!("last backup  never: run `aurora-locus keys backup --out <file>`"),
            }
            let a = &v["accounts"];
            println!(
                "accounts     {} list the current key, {} only a secondary one, {} no held key, {} not checked yet",
                a["listingCurrent"],
                a["listingOnlySecondary"],
                a["listingNoHeldKey"],
                a["notChecked"]
            );
            Ok(())
        }
        KeysCmd::Backup {
            out,
            passphrase_file,
        } => {
            if out.exists() {
                return Err(format!("{} exists; choose a new file", out.display()));
            }
            let pass = match &passphrase_file {
                Some(f) => read_key(f)?,
                None => zeroize::Zeroizing::new(secret(
                    "A passphrase for the backup (at least 12 characters)",
                )?),
            };
            let (status, bytes) = c
                .call_raw(
                    &lx("owner.keys.backup"),
                    &[],
                    Some(json!({"passphrase": *pass})),
                )
                .await?;
            if !(200..300).contains(&status) {
                return Err(answer_error(status, &answer_json(&bytes)));
            }
            // Read it back before keeping it: a cut-off or damaged backup
            // fails here, not on the day it's needed.
            let (_, entries) = locus_core::key_backup::open(&bytes, &pass)
                .map_err(|e| format!("the backup didn't check out, nothing was written: {e}"))?;
            write_private(&out, &bytes)?;
            println!(
                "Wrote {} ({} keys and secrets). Keep it, and its passphrase, away from this server.",
                out.display(),
                entries.len()
            );
            Ok(())
        }
        KeysCmd::Set(KeysSetCmd::PlcRotationKey {
            generate,
            file,
            kms_key_id,
            acknowledge_no_backup,
            discard_pending,
            confirm,
            acknowledge_unconfirmed,
            yes,
        }) => {
            let mut body = json!({
                "generate": generate,
                "acknowledgeNoBackup": acknowledge_no_backup,
                "acknowledgeUnconfirmed": acknowledge_unconfirmed,
                "discardPending": discard_pending,
                "confirm": confirm,
            });
            if let Some(f) = &file {
                body["privateKeyHex"] = json!(*read_key(f)?);
            }
            if let Some(id) = &kms_key_id {
                body["kmsKeyId"] = json!(id);
            }
            let what = if confirm.is_some() {
                "Record the shard as set to the pending PLC rotation key"
            } else if discard_pending {
                "Remove the pending PLC rotation key"
            } else if acknowledge_no_backup {
                "Make the pending PLC rotation key current without a key backup that holds it"
            } else {
                "Store a new pending PLC rotation key for this PDS"
            };
            let body = merge(body, reauth(c, what, yes)?);
            let v = c
                .call(&lx("owner.keys.setPlcRotationKey"), &[], Some(body))
                .await?;
            println!(
                "{} is {}.",
                v["didKey"].as_str().unwrap_or(""),
                v["role"].as_str().unwrap_or("")
            );
            if let Some(next) = v["next"].as_str() {
                println!("{next}");
            }
            Ok(())
        }
        KeysCmd::Set(KeysSetCmd::JwtSecret { file, yes }) => {
            set_secret(
                c,
                "jwt-secret",
                &file,
                yes,
                "Replace the JWT secret (every legacy session signs out)",
            )
            .await
        }
        KeysCmd::Set(KeysSetCmd::BackupPassphrase { file, yes }) => {
            set_secret(
                c,
                "backup-passphrase",
                &file,
                yes,
                "Set the scheduled backups' key backup passphrase",
            )
            .await
        }
        KeysCmd::Set(KeysSetCmd::DpopSecret { file, yes }) => {
            set_secret(
                c,
                "dpop-secret",
                &file,
                yes,
                "Replace the DPoP nonce secret",
            )
            .await
        }
        KeysCmd::Set(KeysSetCmd::RateLimitBypassKey { file, remove, yes }) => {
            set_optional_secret(
                c,
                "rate-limit-bypass-key",
                file.as_deref().filter(|_| !remove),
                yes,
                "Change the rate-limit bypass key",
            )
            .await
        }
        KeysCmd::Set(KeysSetCmd::MetricsToken { file, remove, yes }) => {
            set_optional_secret(
                c,
                "metrics-token",
                file.as_deref().filter(|_| !remove),
                yes,
                "Change the metrics token",
            )
            .await
        }
        KeysCmd::Set(KeysSetCmd::HcaptchaSecret { file, yes }) => {
            set_secret(
                c,
                "hcaptcha-secret",
                &file,
                yes,
                "Replace the hCaptcha secret",
            )
            .await
        }
        KeysCmd::Set(KeysSetCmd::EntrywayVerifyKey {
            file,
            revoke_previous,
            yes,
        }) => {
            set_entryway(
                c,
                "entryway-verify-key",
                &file,
                revoke_previous,
                yes,
                "Set the entryway's token verify key",
            )
            .await
        }
        KeysCmd::Set(KeysSetCmd::EntrywayPlcRotationKey {
            file,
            revoke_previous,
            yes,
        }) => {
            set_entryway(
                c,
                "entryway-plc-rotation-key",
                &file,
                revoke_previous,
                yes,
                "Set the entryway's PLC rotation key",
            )
            .await
        }
        KeysCmd::Set(KeysSetCmd::EntrywayAdminToken { file, yes }) => {
            set_entryway(
                c,
                "entryway-admin-token",
                &file,
                false,
                yes,
                "Replace the admin token used toward the entryway",
            )
            .await
        }
        KeysCmd::RotateEntrywayKey { confirm, yes } => {
            let body = match &confirm {
                Some(name) => json!({"confirm": name}),
                None => reauth(c, "Rotate the entryway's token key", yes)?,
            };
            let v = c
                .call(&lx("owner.keys.rotateEntrywayKey"), &[], Some(body))
                .await?;
            match confirm {
                Some(name) => println!(
                    "{name} confirmed for {}.",
                    v["newKey"].as_str().unwrap_or("")
                ),
                None => {
                    println!(
                        "New token key {} (old {}); locus shards get it now.",
                        v["newKey"].as_str().unwrap_or(""),
                        v["oldKey"].as_str().unwrap_or("")
                    );
                    for n in v["confirmByHand"].as_array().into_iter().flatten() {
                        println!(
                            "  {}: set it there, then `keys rotate-entryway-key --confirm {}`",
                            n.as_str().unwrap_or(""),
                            n.as_str().unwrap_or("")
                        );
                    }
                }
            }
            Ok(())
        }
        KeysCmd::RotateServiceKey { yes } => {
            let body = reauth(c, "Give the service DID a new signing key", yes)?;
            let v = c
                .call(&lx("owner.keys.rotateServiceKey"), &[], Some(body))
                .await?;
            println!(
                "The service key is now {}.",
                v["didKey"].as_str().unwrap_or("")
            );
            Ok(())
        }
        KeysCmd::RotateAccount {
            dids,
            file,
            recovery: true,
        } if dids.is_empty() && file.is_none() => {
            let v = c
                .call(
                    &lx("admin.keys.rotateAccountKeys"),
                    &[],
                    Some(json!({"recovery": true})),
                )
                .await?;
            report_results(&v)
        }
        KeysCmd::RotateAccount { dids, file, .. } => {
            let dids = dids_from(dids, file.as_deref(), true)?;
            for chunk in dids.chunks(50) {
                let v = c
                    .call(
                        &lx("admin.keys.rotateAccountKeys"),
                        &[],
                        Some(json!({"dids": chunk})),
                    )
                    .await?;
                report_results(&v)?;
            }
            Ok(())
        }
        KeysCmd::Import {
            backup,
            passphrase_file,
            yes,
        } => {
            let file = std::fs::read(&backup).map_err(|e| format!("{}: {e}", backup.display()))?;
            let header = locus_core::key_backup::header(&file).map_err(|e| e.to_string())?;
            println!(
                "A key backup of {}, made {}.",
                header.service_did,
                ago(header.created_at)
            );
            let pass = match &passphrase_file {
                Some(f) => read_key(f)?,
                None => zeroize::Zeroizing::new(
                    rpassword::prompt_password("Its passphrase: ").map_err(|e| e.to_string())?,
                ),
            };
            // Checked here first, so a wrong passphrase costs no round trip.
            locus_core::key_backup::open(&file, &pass).map_err(|e| e.to_string())?;
            let auth = reauth(c, "Import keys from this backup", yes)?;
            let mut head = merge(json!({"passphrase": *pass}), auth)
                .to_string()
                .into_bytes();
            head.push(b'\n');
            head.extend_from_slice(&file);
            let v = c
                .call_bytes(&lx("owner.keys.import"), head, "application/octet-stream")
                .await?;
            println!(
                "PLC rotation keys added: {}",
                v["plcKeysAdded"].as_array().map_or(0, Vec::len)
            );
            println!(
                "Account signing keys restored: {} (kept: {}, skipped: {})",
                v["signingKeysReplaced"].as_array().map_or(0, Vec::len),
                v["signingKeysKept"],
                v["skipped"]
            );
            for a in v["listNeitherKey"].as_array().cloned().unwrap_or_default() {
                println!(
                    "  lists neither key: {}{}",
                    a["did"].as_str().unwrap_or(""),
                    a["error"]
                        .as_str()
                        .map(|e| format!(" ({e})"))
                        .unwrap_or_default()
                );
            }
            if let Some(n) = v["next"].as_str() {
                println!("{n}");
            }
            Ok(())
        }
        KeysCmd::Rewrap { .. } => Err("keys rewrap runs offline, from main".into()),
        KeysCmd::DropPlcKey { did_key, yes } => {
            let body = merge(
                json!({"didKey": did_key}),
                reauth(c, &format!("Forget the PLC rotation key {did_key}"), yes)?,
            );
            let v = c
                .call(&lx("owner.keys.dropPlcKey"), &[], Some(body))
                .await?;
            println!("{did_key} is no longer held.");
            if let Some(next) = v["next"].as_str() {
                println!("{next}");
            }
            Ok(())
        }
    }
}

/// Runs an online command.
pub async fn run(c: &Client, cmd: AdminCmd) -> Result<(), String> {
    let lx = |m: &str| format!("{NS}.{m}");
    match cmd {
        AdminCmd::Keys(k) => keys(c, k).await,
        AdminCmd::Repo(RepoCmd::Rebuild { did }) => {
            print(
                &c.call(&lx("admin.repo.rebuild"), &[], Some(json!({"did": did})))
                    .await?,
            );
            Ok(())
        }
        AdminCmd::Repair(RepairCmd::Repo { did }) => {
            print(
                &c.call(&lx("admin.repo.repair"), &[], Some(json!({"did": did})))
                    .await?,
            );
            Ok(())
        }
        AdminCmd::Sequencer(SequencerCmd::Recover { did, since }) => {
            print(
                &c.call(
                    &lx("admin.repo.recoverFromSequencer"),
                    &[],
                    Some(json!({"did": did, "since": since})),
                )
                .await?,
            );
            Ok(())
        }
        AdminCmd::Repair(RepairCmd::Repos { .. }) => {
            print(
                &c.call(&lx("admin.repo.repairFromSequencer"), &[], Some(json!({})))
                    .await?,
            );
            Ok(())
        }
        AdminCmd::Repair(RepairCmd::Identity { did }) => {
            print(
                &c.call(&lx("admin.identity.repair"), &[], Some(json!({"did": did})))
                    .await?,
            );
            Ok(())
        }
        AdminCmd::Repair(RepairCmd::Tombstone { did, yes }) => {
            confirm(
                &format!(
                    "This tombstones {did} in the PLC directory: the DID can never be used again"
                ),
                yes,
            )?;
            let v = c
                .call(
                    &lx("admin.identity.tombstone"),
                    &[],
                    Some(json!({"did": did})),
                )
                .await?;
            if v["outcome"] == "queued" {
                println!(
                    "PLC didn't answer clearly; the tombstone of {did} is queued and retried."
                );
            } else {
                println!("Tombstoned {did}.");
            }
            Ok(())
        }
        AdminCmd::Shard(ShardCmd::Add {
            shard_url,
            admin_password_file,
            name,
            weight,
            confirm_non_locus,
        }) => {
            let pw = read_key(&admin_password_file)?;
            let v = c
                .call(
                    &lx("owner.shard.add"),
                    &[],
                    Some(json!({"url": shard_url, "adminPassword": *pw, "name": name,
                                "weight": weight, "confirmNonLocus": confirm_non_locus})),
                )
                .await?;
            print_shard(&v);
            Ok(())
        }
        AdminCmd::Shard(ShardCmd::List) => {
            let v = c.call(&lx("owner.shard.list"), &[], None).await?;
            for sh in v["shards"].as_array().into_iter().flatten() {
                print_shard(sh);
            }
            Ok(())
        }
        AdminCmd::Shard(ShardCmd::Weight { name, weight }) => {
            let v = c
                .call(
                    &lx("owner.shard.update"),
                    &[],
                    Some(json!({"name": name, "weight": weight})),
                )
                .await?;
            print_shard(&v);
            Ok(())
        }
        AdminCmd::Shard(ShardCmd::Drain { name, undo }) => {
            let v = c
                .call(
                    &lx("owner.shard.update"),
                    &[],
                    Some(json!({"name": name, "draining": !undo})),
                )
                .await?;
            print_shard(&v);
            Ok(())
        }
        AdminCmd::Backup(BackupCmd::Create {
            passphrase_file,
            no_keys,
            wait,
        }) => {
            let passphrase = if no_keys {
                None
            } else {
                Some(match &passphrase_file {
                    Some(f) => read_key(f)?,
                    None => zeroize::Zeroizing::new(secret(
                        "A passphrase for the key backup (at least 12 characters)",
                    )?),
                })
            };
            let v = c
                .call(
                    &lx("owner.backup.create"),
                    &[],
                    Some(json!({"passphrase": passphrase.as_deref().map(String::as_str)})),
                )
                .await?;
            let id = v["id"].as_str().unwrap_or("").to_owned();
            println!(
                "Backup {id} started, into {}.",
                v["dir"].as_str().unwrap_or("")
            );
            if wait {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    let l = c.call(&lx("viewer.backup.list"), &[], None).await?;
                    let run = l["backups"]
                        .as_array()
                        .and_then(|b| b.iter().find(|r| r["id"] == json!(id)).cloned())
                        .unwrap_or_default();
                    match run["status"].as_str() {
                        Some("running") => continue,
                        Some("done") => {
                            println!(
                                "Done: {} objects ({} missing), key backup: {}.",
                                run["objects"], run["missing"], run["keysBackup"]
                            );
                            return Ok(());
                        }
                        _ => {
                            return Err(format!(
                                "The backup failed: {}",
                                run["error"].as_str().unwrap_or("?")
                            ));
                        }
                    }
                }
            }
            Ok(())
        }
        AdminCmd::Migrate(MigrateCmd::Blobs {
            to,
            disk_root,
            cancel,
            status,
            accept_missing,
        }) => {
            if cancel {
                let v = c
                    .call(&lx("admin.migrateBlobs.cancel"), &[], Some(json!({})))
                    .await?;
                println!(
                    "Migration {} cancelled; objects it copied to the target are left there.",
                    v["id"].as_str().unwrap_or("")
                );
            } else if accept_missing {
                let v = c
                    .call(
                        &lx("admin.migrateBlobs.acceptMissing"),
                        &[],
                        Some(json!({})),
                    )
                    .await?;
                println!("{} missing objects acknowledged.", v["acknowledged"]);
            } else if let Some(to) = to {
                let to = match to {
                    crate::restore::BackendKind::Disk => "disk",
                    crate::restore::BackendKind::S3 => "s3",
                };
                let v = c
                    .call(
                        &lx("admin.migrateBlobs.start"),
                        &[],
                        Some(json!({"to": to, "diskRoot": disk_root})),
                    )
                    .await?;
                println!(
                    "Migration {} to {to} started; `aurora-locus migrate blobs --status` follows it.",
                    v["id"].as_str().unwrap_or("")
                );
            } else if status {
                let v = c.call(&lx("viewer.migrateBlobs.status"), &[], None).await?;
                let b = &v["backend"];
                println!(
                    "active backend {} (epoch {}{})",
                    b["active"].as_str().unwrap_or(""),
                    b["epoch"],
                    if b["paused"] == json!(true) {
                        ", paused"
                    } else {
                        ""
                    }
                );
                let m = &v["migration"];
                if m.is_null() {
                    println!("no migration");
                } else {
                    println!(
                        "migration {} to {}: {} after {} passes (copied through {}, verified through {})",
                        m["id"].as_str().unwrap_or(""),
                        m["to"].as_str().unwrap_or(""),
                        m["phase"].as_str().unwrap_or(""),
                        m["passes"],
                        m["copiedThrough"],
                        m["verifiedThrough"]
                    );
                    if let Some(n) = m["note"].as_str() {
                        println!("  {n}");
                    }
                }
                for k in v["missingSources"].as_array().cloned().unwrap_or_default() {
                    println!(
                        "  missing from the source: {}{}",
                        k["key"].as_str().unwrap_or(""),
                        if k["acknowledged"] == json!(true) {
                            " (acknowledged)"
                        } else {
                            ""
                        }
                    );
                }
            } else {
                return Err("give --to, --status, --cancel or --accept-missing".into());
            }
            Ok(())
        }
        AdminCmd::Migrate(MigrateCmd::Hostname {
            new,
            confirm,
            cancel,
            close,
            status,
            skip_checks,
            yes,
        }) => {
            if let Some(host) = new {
                let v = c
                    .call(
                        &lx("owner.hostname.prepare"),
                        &[],
                        Some(json!({"host": host})),
                    )
                    .await?;
                println!("{} is prepared.", v["host"].as_str().unwrap_or(""));
                if let Some(n) = v["next"].as_str() {
                    println!("{n}");
                }
            } else if confirm {
                let what = "Move this PDS to the prepared hostname: every OAuth session must sign in again, \
                            and it isn't reversible in practice";
                let body = merge(json!({"skipChecks": skip_checks}), reauth(c, what, yes)?);
                let v = c
                    .call(&lx("owner.hostname.confirm"), &[], Some(body))
                    .await?;
                println!("{} is the hostname now.", v["host"].as_str().unwrap_or(""));
                if let Some(n) = v["note"].as_str() {
                    println!("{n}");
                }
            } else if cancel {
                c.call(&lx("owner.hostname.cancel"), &[], Some(json!({})))
                    .await?;
                println!("The prepared hostname is cleared.");
            } else if close {
                let v = c
                    .call(&lx("owner.hostname.close"), &[], Some(json!({})))
                    .await?;
                println!(
                    "Closed, with {} accounts still pointing at the old hostname.",
                    v["stragglers"]
                );
            } else if status {
                let v = c.call(&lx("viewer.hostname.status"), &[], None).await?;
                println!("hostname {}", v["hostname"].as_str().unwrap_or(""));
                for h in v["oldHostsServed"].as_array().cloned().unwrap_or_default() {
                    println!("  still served in full: {}", h.as_str().unwrap_or(""));
                }
                if let Some(c) = v["candidate"].as_str() {
                    println!("  prepared: {c}");
                }
                for chk in v["prechecks"].as_array().cloned().unwrap_or_default() {
                    println!(
                        "    {} {}{}",
                        if chk["ok"] == json!(true) {
                            "ok  "
                        } else {
                            "FAIL"
                        },
                        chk["check"].as_str().unwrap_or(""),
                        chk["why"]
                            .as_str()
                            .filter(|w| !w.is_empty())
                            .map(|w| format!(": {w}"))
                            .unwrap_or_default()
                    );
                }
                for h in v["formerHosts"].as_array().cloned().unwrap_or_default() {
                    println!("  former: {}", h.as_str().unwrap_or(""));
                }
                for m in v["migrations"].as_array().cloned().unwrap_or_default() {
                    println!(
                        "migration {} → {}: {}",
                        m["from"].as_str().unwrap_or(""),
                        m["to"].as_str().unwrap_or(""),
                        m["state"].as_str().unwrap_or("")
                    );
                    for x in m["stragglers"].as_array().cloned().unwrap_or_default() {
                        println!(
                            "    still on the old host: {} ({})",
                            x["did"].as_str().unwrap_or(""),
                            x["reason"].as_str().unwrap_or("")
                        );
                    }
                }
            } else {
                return Err(
                    "give a new hostname, or --confirm, --cancel, --close or --status".into(),
                );
            }
            Ok(())
        }
        AdminCmd::Migrate(MigrateCmd::Storage { .. }) => {
            Err("migrate storage runs offline, from main".into())
        }
        AdminCmd::Backup(BackupCmd::List) => {
            let l = c.call(&lx("viewer.backup.list"), &[], None).await?;
            for r in l["backups"].as_array().cloned().unwrap_or_default() {
                println!(
                    "{}  {:<7}  {} objects, {} missing  {}",
                    r["id"].as_str().unwrap_or(""),
                    r["status"].as_str().unwrap_or(""),
                    r["objects"],
                    r["missing"],
                    r["dir"].as_str().unwrap_or("")
                );
            }
            Ok(())
        }
        AdminCmd::Backup(_) => Err("backup restore and post-restore run offline, from main".into()),
        AdminCmd::Identity(IdentityCmd::PublishKemKeys {
            batch,
            interval_ms,
            retry,
            yes,
        }) => {
            confirm(
                "This adds an #atproto_kem key to the DID document of every account \
                 that lacks one, with a PLC operation for each did:plc",
                yes,
            )?;
            let mut after = String::new();
            let mut tally: std::collections::BTreeMap<String, u64> = Default::default();
            loop {
                let v = c
                    .call(
                        &lx("admin.identity.publishKemKeys"),
                        &[],
                        Some(json!({"after": after, "limit": batch, "retry": retry})),
                    )
                    .await?;
                let results = v["results"].as_array().cloned().unwrap_or_default();
                let mut published = false;
                for r in &results {
                    let outcome = r["outcome"].as_str().unwrap_or("?");
                    published |= outcome == "published";
                    *tally.entry(outcome.to_owned()).or_default() += 1;
                    match r["reason"].as_str() {
                        Some(why) => {
                            println!("{} {outcome}: {why}", r["did"].as_str().unwrap_or(""))
                        }
                        None => println!("{} {outcome}", r["did"].as_str().unwrap_or("")),
                    }
                }
                match v["cursor"].as_str() {
                    Some(next) => after = next.to_owned(),
                    None => break,
                }
                if published {
                    tokio::time::sleep(std::time::Duration::from_millis(interval_ms)).await;
                }
            }
            let summary: Vec<String> = tally.iter().map(|(k, n)| format!("{n} {k}")).collect();
            println!(
                "Done: {}.",
                if summary.is_empty() {
                    "nothing to do".to_owned()
                } else {
                    summary.join(", ")
                }
            );
            Ok(())
        }
        AdminCmd::Identity(IdentityCmd::Publish { dids, file }) => {
            let dids = dids_from(dids, file.as_deref(), false)?;
            let v = c
                .call(
                    &lx("admin.identity.publish"),
                    &[],
                    Some(json!({"dids": dids})),
                )
                .await?;
            report_results(&v)
        }
        AdminCmd::Status => {
            let caps = c.call(&lx("describeCapabilities"), &[], None).await?;
            println!("aurora-locus {}", caps["version"].as_str().unwrap_or("?"));
            let jobs = c.call(&lx("viewer.listJobs"), &[], None).await?;
            for j in jobs["jobs"].as_array().cloned().unwrap_or_default() {
                let state = if j["lastError"].is_null() {
                    "ok".to_owned()
                } else {
                    format!("failing: {}", j["lastError"].as_str().unwrap_or(""))
                };
                println!("  job {:<24} {}", j["name"].as_str().unwrap_or(""), state);
            }
            let kr = c
                .call(&lx("viewer.kryphocron.getStatus"), &[], None)
                .await?;
            println!(
                "  private posts: {}",
                if kr["privateTierEnabled"].as_bool().unwrap_or(false) {
                    "on"
                } else {
                    "off"
                }
            );
            Ok(())
        }
        AdminCmd::Account(a) => account(c, a).await,
        AdminCmd::Invite(i) => match i {
            InviteCmd::Create { count, uses } => {
                print(
                    &c.call(
                        "com.atproto.server.createInviteCodes",
                        &[],
                        Some(json!({"codeCount": count, "useCount": uses})),
                    )
                    .await?,
                );
                Ok(())
            }
            InviteCmd::List { by_usage } => {
                print(
                    &c.call(
                        "com.atproto.admin.getInviteCodes",
                        &q(&[("sort", if by_usage { "usage" } else { "recent" })]),
                        None,
                    )
                    .await?,
                );
                Ok(())
            }
            InviteCmd::Disable { code } => {
                c.call(
                    "com.atproto.admin.disableInviteCodes",
                    &[],
                    Some(json!({"codes": [code]})),
                )
                .await?;
                println!("Disabled.");
                Ok(())
            }
        },
        AdminCmd::Settings(st) => match st {
            SettingsCmd::Get { key } => {
                let all = settings(c).await?;
                match key {
                    Some(k) => print(
                        &all.iter()
                            .find(|(n, _)| *n == k)
                            .ok_or(format!("no setting {k}"))?
                            .1,
                    ),
                    None => print(&Value::Object(all.into_iter().collect())),
                }
                Ok(())
            }
            SettingsCmd::List => {
                for (k, v) in settings(c).await? {
                    println!("{k} = {v}");
                }
                Ok(())
            }
            SettingsCmd::Export => {
                print(&Value::Object(settings(c).await?.into_iter().collect()));
                Ok(())
            }
            SettingsCmd::Set {
                key,
                value,
                allow_insecure_http,
            } => {
                c.call(
                    &lx("admin.setSetting"),
                    &[],
                    Some(json!({
                        "key": key,
                        "value": setting_value(&value),
                        "allowInsecureHttp": allow_insecure_http,
                    })),
                )
                .await?;
                println!("Set {key}. It applies now.");
                Ok(())
            }
            SettingsCmd::Import { file, yes } => {
                let text = std::fs::read_to_string(&file)
                    .map_err(|e| format!("{}: {e}", file.display()))?;
                let map: serde_json::Map<String, Value> =
                    serde_json::from_str(&text).map_err(|e| format!("{}: {e}", file.display()))?;
                confirm(&format!("This sets {} settings", map.len()), yes)?;
                for (k, v) in map {
                    match c
                        .call(
                            &lx("admin.setSetting"),
                            &[],
                            Some(json!({"key": k, "value": v})),
                        )
                        .await
                    {
                        Ok(_) => println!("set {k}"),
                        Err(e) => println!("skipped {k}: {e}"),
                    }
                }
                Ok(())
            }
        },
        AdminCmd::Cairn(cmd) => cairn(c, cmd).await,
        AdminCmd::Umbrae(UmbraeCmd::Community(cmd)) => community(c, cmd).await,
        AdminCmd::Operator(o) => match o {
            OperatorCmd::Add { username, role } => {
                let pw = secret(&format!("Password for {username} (12 characters or more)"))?;
                c.call(
                    &lx("owner.createOperator"),
                    &[],
                    Some(json!({"username": username, "password": pw, "role": role})),
                )
                .await?;
                println!("Added {username} ({role}).");
                Ok(())
            }
            OperatorCmd::Remove { username, yes } => {
                confirm(&format!("This disables the operator {username}"), yes)?;
                c.call(
                    &lx("owner.updateOperator"),
                    &[],
                    Some(json!({"username": username, "disabled": true})),
                )
                .await?;
                println!("Disabled {username}.");
                Ok(())
            }
            OperatorCmd::List => {
                print(&c.call(&lx("owner.listOperators"), &[], None).await?);
                Ok(())
            }
            OperatorCmd::ResetPassword { username } => {
                let pw = secret(&format!("New password for {username}"))?;
                c.call(
                    &lx("owner.updateOperator"),
                    &[],
                    Some(json!({"username": username, "password": pw})),
                )
                .await?;
                println!("Changed; {username}'s console sign-ins ended.");
                Ok(())
            }
            OperatorCmd::SetRole { username, role } => {
                c.call(
                    &lx("owner.updateOperator"),
                    &[],
                    Some(json!({"username": username, "role": role})),
                )
                .await?;
                println!("{username} is now {role}.");
                Ok(())
            }
        },
        AdminCmd::Moderation(m) => match m {
            ModerationCmd::Status { subject: s, blob } => {
                print(
                    &c.call(
                        "com.atproto.admin.getSubjectStatus",
                        &subject_query(&s, blob.as_deref()),
                        None,
                    )
                    .await?,
                );
                Ok(())
            }
            ModerationCmd::Takedown {
                subject: s,
                blob,
                reference,
            } => {
                let mut t = json!({"applied": true});
                if let Some(r) = reference {
                    t["ref"] = json!(r);
                }
                print(
                    &c.call(
                        "com.atproto.admin.updateSubjectStatus",
                        &[],
                        Some(json!({"subject": subject(&s, blob.as_deref()), "takedown": t})),
                    )
                    .await?,
                );
                Ok(())
            }
            ModerationCmd::Restore { subject: s, blob } => {
                print(&c.call("com.atproto.admin.updateSubjectStatus", &[], Some(json!({"subject": subject(&s, blob.as_deref()), "takedown": {"applied": false}}))).await?);
                Ok(())
            }
        },
        AdminCmd::Crawl(CrawlCmd::Request) => {
            print(
                &c.call(&lx("admin.requestCrawl"), &[], Some(json!({})))
                    .await?,
            );
            Ok(())
        }
        AdminCmd::Jobs(JobsCmd::List) => {
            print(&c.call(&lx("viewer.listJobs"), &[], None).await?);
            Ok(())
        }
        AdminCmd::Jobs(JobsCmd::Run { name }) => {
            c.call(&lx("admin.jobs.runNow"), &[], Some(json!({"name": name})))
                .await?;
            println!("{name} runs within seconds.");
            Ok(())
        }
        AdminCmd::Jobs(JobsCmd::Pause { name, resume }) => {
            c.call(
                &lx("admin.jobs.setPaused"),
                &[],
                Some(json!({"name": name, "paused": !resume})),
            )
            .await?;
            println!("{name} {}.", if resume { "resumed" } else { "paused" });
            Ok(())
        }
        AdminCmd::Kryphocron(k) => {
            let v = match k {
                KryphocronCmd::RotateNow => {
                    c.call(&lx("admin.kryphocron.rotateNow"), &[], Some(json!({})))
                        .await?
                }
                KryphocronCmd::Status => {
                    c.call(&lx("viewer.kryphocron.getStatus"), &[], None)
                        .await?
                }
                KryphocronCmd::Audit { limit } => {
                    c.call(
                        &lx("viewer.kryphocron.getAuditLog"),
                        &q(&[("limit", &limit.to_string())]),
                        None,
                    )
                    .await?
                }
            };
            print(&v);
            Ok(())
        }
        AdminCmd::Call { nsid, params, body } => {
            let query: Vec<(String, String)> = params
                .iter()
                .map(|p| {
                    p.split_once('=')
                        .map(|(k, v)| (k.to_owned(), v.to_owned()))
                        .ok_or(format!("{p}: expected key=value"))
                })
                .collect::<Result<_, _>>()?;
            let body = body
                .map(|b| serde_json::from_str::<Value>(&b).map_err(|e| format!("--body: {e}")))
                .transpose()?;
            print(&c.call(&nsid, &query, body).await?);
            Ok(())
        }
    }
}

async fn account(c: &Client, a: AccountCmd) -> Result<(), String> {
    let lx = |m: &str| format!("{NS}.{m}");
    let repo = |did: &str| json!({"$type": "com.atproto.admin.defs#repoRef", "did": did});
    match a {
        AccountCmd::List { query } => {
            let v = c
                .call(
                    "com.atproto.admin.searchAccounts",
                    &q(&[("q", query.as_deref().unwrap_or(""))]),
                    None,
                )
                .await?;
            for acct in v["accounts"].as_array().cloned().unwrap_or_default() {
                println!(
                    "{}  @{}  {}",
                    acct["did"].as_str().unwrap_or(""),
                    acct["handle"].as_str().unwrap_or(""),
                    acct["email"].as_str().unwrap_or("")
                );
            }
        }
        AccountCmd::Show { did } => {
            let mut info = c
                .call(
                    "com.atproto.admin.getAccountInfo",
                    &q(&[("did", &did)]),
                    None,
                )
                .await?;
            info["subjectStatus"] = c
                .call(
                    "com.atproto.admin.getSubjectStatus",
                    &q(&[("did", &did)]),
                    None,
                )
                .await?;
            print(&info);
        }
        AccountCmd::Create { handle, email } => {
            let pw = secret(&format!("Password for {handle}"))?;
            let mut body = json!({"handle": handle, "email": email, "password": pw});
            let invite = c
                .call(
                    "com.atproto.server.createInviteCode",
                    &[],
                    Some(json!({"useCount": 1})),
                )
                .await?;
            body["inviteCode"] = invite["code"].clone();
            let v = c
                .call("com.atproto.server.createAccount", &[], Some(body))
                .await?;
            println!(
                "Created @{} ({}).",
                v["handle"].as_str().unwrap_or(""),
                v["did"].as_str().unwrap_or("")
            );
        }
        AccountCmd::Delete { did, yes } => {
            confirm(
                &format!("This deletes {did}: its repo, records and blobs, for good"),
                yes,
            )?;
            c.call(
                "com.atproto.admin.deleteAccount",
                &[],
                Some(json!({"did": did})),
            )
            .await?;
            println!("Deleting {did}.");
        }
        AccountCmd::Takedown { did, reference } => {
            let mut t = json!({"applied": true});
            if let Some(r) = reference {
                t["ref"] = json!(r);
            }
            c.call(
                "com.atproto.admin.updateSubjectStatus",
                &[],
                Some(json!({"subject": repo(&did), "takedown": t})),
            )
            .await?;
            println!("Taken down.");
        }
        AccountCmd::Untakedown { did } => {
            c.call(
                "com.atproto.admin.updateSubjectStatus",
                &[],
                Some(json!({"subject": repo(&did), "takedown": {"applied": false}})),
            )
            .await?;
            println!("Takedown reversed.");
        }
        AccountCmd::Suspend {
            did,
            days,
            until,
            note,
        } => {
            let v = c
                .call(
                    &lx("moderator.account.suspend"),
                    &[],
                    Some(json!({"did": did, "days": days, "until": until, "note": note})),
                )
                .await?;
            println!(
                "Suspended until {}.",
                v["until"].as_str().unwrap_or("the time given")
            );
        }
        AccountCmd::Unsuspend { did } => {
            c.call(
                &lx("moderator.account.unsuspend"),
                &[],
                Some(json!({"did": did})),
            )
            .await?;
            println!("Suspension lifted.");
        }
        AccountCmd::ResetPassword { did } => {
            let pw = secret("New password")?;
            c.call(
                "com.atproto.admin.updateAccountPassword",
                &[],
                Some(json!({"did": did, "password": pw})),
            )
            .await?;
            println!("Changed; every sign-in of the account ended.");
        }
        AccountCmd::SetHandle { did, handle } => {
            c.call(
                "com.atproto.admin.updateAccountHandle",
                &[],
                Some(json!({"did": did, "handle": handle})),
            )
            .await?;
            println!("Handle changed.");
        }
        AccountCmd::SetEmail { did, email } => {
            c.call(
                "com.atproto.admin.updateAccountEmail",
                &[],
                Some(json!({"account": did, "email": email})),
            )
            .await?;
            println!("Email changed.");
        }
        AccountCmd::PrivateTier { did, state } => {
            let blocked = matches!(state, BlockState::Block);
            c.call(
                &lx("moderator.account.setPrivateTierBlock"),
                &[],
                Some(json!({"did": did, "blocked": blocked})),
            )
            .await?;
            println!(
                "{}",
                if blocked {
                    "Private posts blocked here."
                } else {
                    "Private posts allowed again."
                }
            );
        }
        AccountCmd::ImportStatus { did } => {
            print(
                &c.call(
                    &lx("viewer.account.getImportStatus"),
                    &q(&[("did", &did)]),
                    None,
                )
                .await?,
            );
        }
    }
    Ok(())
}

/// `healthcheck`: GET `/xrpc/_health`, exit 0 on 200.
pub async fn healthcheck(url: &str) -> i32 {
    let target = format!("{}/xrpc/_health", url.trim_end_matches('/'));
    match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
    {
        Ok(c) => match c.get(&target).send().await {
            Ok(r) if r.status().is_success() => 0,
            Ok(r) => {
                eprintln!("{target}: HTTP {}", r.status());
                1
            }
            Err(e) => {
                eprintln!("{target}: {e}");
                1
            }
        },
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunked_bodies_decode() {
        assert_eq!(
            dechunk(b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n"),
            b"hello world"
        );
        assert_eq!(dechunk(b""), b"");
    }

    #[test]
    fn setting_values_are_json_or_text() {
        assert_eq!(setting_value("true"), json!(true));
        assert_eq!(setting_value("[\"a\"]"), json!(["a"]));
        assert_eq!(setting_value("info"), json!("info"));
    }
}
