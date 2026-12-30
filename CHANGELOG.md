# Changelog

All notable changes to aurora-locus are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Security

- serde_json 1.0.157: a crafted JSON request body could overflow the
  stack and stop the server, without signing in (RUSTSEC-2026-0650). It
  also fixes RUSTSEC-2026-0649 and 0659, which Locus's code doesn't
  reach.
- lettre 0.11.26: a long email with very many line breaks took quadratic
  time to send (RUSTSEC-2026-0666), and STARTTLS was skipped with mail
  servers that announce it in lower case. It also fixes
  RUSTSEC-2026-0665 and 0667 to 0669, which Locus's code doesn't reach.
- p521 0.14.1 and ecdsa 0.17.1 (RUSTSEC-2026-0662). Locus only verifies
  P-521 signatures, so none of its keys were exposed.
- OAuth clients' RSA signatures are verified with rsa 0.10, which fixes
  RUSTSEC-2023-0071. That attack needs a private key, and Locus holds no
  RSA private key. The keys accepted are the same: 2048 to 4096 bits.
- sqlx 0.9 and SQLite 3.54: opening a database beside a crafted `-wal`
  file could return uninitialized memory (RUSTSEC-2026-0459). Existing
  databases open as they are.

### Changed

- A Postgres password read from a `.pgpass` file has its backslash
  escapes undone, as `psql` does. Only a password written there with an
  unescaped backslash needs changing.

## [0.3.0] - 2026-12-03

### Added

- OAuth grants keep `space:` scopes, in the reference's canonical form.
  At issuance a grant naming no collections takes the ones its space type
  declares, and a type that can't be resolved fails the grant;
  `authority=self` becomes the granting account. `transition:generic`
  never covers a space.
- Each new account gets an `#atproto_kem` key (P-256) for spaces: a new
  did:plc names it in its genesis operation, and a hosted did:web
  document names it. An account migrating in gets one unpublished, which
  `getRecommendedDidCredentials` offers for its next PLC operation. The
  private key is sealed like signing keys and is in key backups; an
  account's key is never replaced.
- `aurora-locus identity publish-kem-keys` puts accounts' `#atproto_kem`
  keys in their DID documents (a PLC operation signed with this PDS's
  rotation key, or a hosted did:web's served document, then `#identity`),
  giving accounts from before KEM keys one first. Accounts this PDS can't
  update are reported with the reason (`rotation-key-not-held`,
  `signing-key-not-held`, `did-web`, `tombstoned`) and left out of later
  runs unless `--retry`; deactivated ones wait until they're active.
- `com.atproto.server.reserveKemKey`, and an entryway's genesis operations
  name a KEM key its shard reserved. `submitPlcOperation` refuses an
  operation naming another KEM key than the account's, or dropping the
  one its document has (`IncorrectKemKey`). With the new setting
  `identity.kem_keys_complete`, every operation must keep it, and
  activation checks the document names it.
- Space repos (atproto spaces): an account writes records into its repo
  in any space with `com.atproto.space.createRecord`, `putRecord`,
  `deleteRecord`, `applyWrites` and `clearRecords` (a `space:` grant, or a
  full session; never an app password). Each write is one commit: a new
  rev, the repo's set hash, and an op log entry per record. Writes to a
  space the account is the authority of need the space to exist here;
  writes to anyone else's space don't. Referenced blobs become permanent;
  the published configuration collections can't be written directly.
  Space writes have their own rate limits (5000 points an hour, 35000 a
  day; create 3, update 2, delete 1). Nothing reaches the public repo or
  the firehose.
- Reading space repos: `getRecord`, `listRecords`, `getLatestCommit`,
  `listRepoOps`, `getRepo` (STAR), `getBlob`, `listBlobs` and
  `listSpaces`, by the account itself or by a syncer presenting a space
  credential, signed for the repo it reads. A syncer must ask for a MAC
  on commit and record responses; it's keyed with the account's
  `#atproto_kem` key. `getDelegationToken` and `notifyCredentialsRevoked`.
  A blob only space records use is never served by the public
  `com.atproto.sync.getBlob`.
- Moving space data: `importRepo` (a space repo from its STAR archive),
  `exportSpaceMeta` and `importSpaceMeta` (a space's configuration and
  writer set).
- An admin takes down a space record with `updateSubjectStatus` on its
  `at:space/` URI: it's hidden from every read, its author's included,
  and the repo's `getRepo` answers `RecordsTakendown` until it's
  restored. The consent page describes `space:` grants, with a warning on
  one that covers every kind of space of every account.
- Outbound HTTPS trusts the system's certificate store as well as the
  bundled roots, so a private CA can be added (`SSL_CERT_FILE`).
- `PDS_DEV_MODE` also applies on a `.test` hostname (reserved for
  testing, never public), as well as a local one.
- Hosting spaces: an account here can be a space's authority.
  `createSpace`, `updateSpace`, `deleteSpace` and `getSpace`, with the
  personal, member and managed space policies; `memberspace.putMembers`,
  `removeMembers` and `listMembers`. A policy (and member list) that asks
  for it is published in the authority's own repo in the space. A deleted
  space keeps a tombstone (`SpaceDeleted`) until it's created again.
  Writers' PDSes tell the host about each write (`notifyRepoUpdate`, in
  process for an account here, retried for 24 hours otherwise); the host
  checks the writer against the policy (a managed space's app is asked,
  failing closed with `UpstreamFailure`), keeps the writer set
  (`listWriters`, `removeWriter`), and tells registered syncers
  (`notifySpaceUpdate`; expiry and deletion notices retried for 72 hours,
  by the new `space-notices` job). `authorizeSpaceSync` issues 10-minute
  space credentials on a user's delegation token and an app's client
  attestation, as the policy allows. Deletion and lapsed-registration
  notices are typed `com.atproto.space.notifySpaceUpdate#spaceDeleted` and
  `#registrationExpired`, as the reference does.
- The setting `umbrae.app` (off by default) runs Locus as an Umbrae app:
  its service DID document names an `#umbrae_app` service, and it has an
  OAuth client identity (`/umbrae/client-metadata.json`, a JWKS) whose key
  signs its client attestations to space hosts.
- As an Umbrae app, Locus keeps communities and their members, and
  answers `com.atproto.managedspace.checkAccess` for its communities'
  spaces (and in process, when it's their host too): nothing for any
  account but the community's labeler, which may write; reads only for its
  own attested client; and only while the space's authority is a writer.
- `aurora-locus umbrae community put|member|list` (and the admin
  endpoints `admin.putCommunity`, `admin.setCommunityMember`,
  `admin.listCommunities`): an operator creates and changes the Umbrae
  app's communities and names their members and moderators. The
  `umbrae.app` setting can be seeded from `LOCUS_UMBRAE_APP`.
- No relay is asked to crawl a `.test` hostname by default, as for a
  local one.
- The Umbrae app serves the community membership methods
  (`tools.umbrae.community.getCommunity`, `listMyCommunities`, `join`,
  `leave`, `listMembers`, `decide`, `invite`, `remove`,
  `cancelInvitation`): to an account here through `atproto-proxy`, and to
  another PDS's members by service auth. Communities join openly, by
  request or by invitation; moderators manage requests, invitations and
  removals; an unlisted community is hidden from strangers.
- The Umbrae app syncs its writers' community spaces (umbrae-sync):
  `tools.umbrae.community.registerSpace` checks the space's published
  policy names the app and syncs it at once; hosts' `notifySpaceUpdate`
  marks a space for the `umbrae-sync` job, which also renews credentials
  and fetches every repo whole daily. A space on this PDS is read in
  process.
- The Umbrae app takes `tools.umbrae.space.putDelegations`: a member of
  one of its communities hands it their profile and block spaces with
  delegation tokens, which it syncs before answering `ok`. It answers
  `wanted` and `callAgainBy` for renewals, drops a copy on a withdraw by
  its owner or when the owner leaves its last community, and answers
  `notWanted` to anyone else and for any other kind of space.
- The Umbrae app serves its communities' records to members:
  `tools.umbrae.community.listRecords` (feeds, feed generators, lists and
  their items, starter packs, verifications and list opt-outs, newest
  first, with references the viewer can't follow removed) and
  `tools.umbrae.community.getBlob` (a blob a record the viewer may see
  refers to, fetched from its holder's host). Visibility follows the
  writers' current roles, the spaces' policies and hidden blocks, checked
  on every call.
- The Umbrae app serves members' hidden profiles
  (`tools.umbrae.actor.getProfile`, `getProfileBlob`), from the profile
  spaces handed to it, to viewers in an audience it can answer for (its
  communities' members, or everyone): the profile without its audience
  list (which only the owner gets), its current status, and their blobs.
  As a private account's serving app it takes the owner's profile and
  block spaces too, and shows the profile to its private audience: whoever
  passes the owner's rules.
- A community quote of a public post stays attached, and notifies its
  author, unless the post's postgate turns quoting off. For an author on
  another PDS, the app reads the postgate from that PDS on its own
  schedule (first within an hour, then about every six hours), never at
  the moment a quote is written or read, and counts it as detached until
  then.
- The Umbrae app serves `tools.umbrae.notification.*` for its communities:
  likes, reposts, replies (to the parent's and derived root's authors),
  quotes, mentions and new posts (for members whose level covers
  communities), decided live by the same rules as the reads, with gates
  applied; join requests to moderators, invitations with where they
  stand, and approvals. `updateSeen` moves a member's seenAt forward, and
  `putPreferences` keeps its new-post level for 7 days.
- The Umbrae app serves private accounts: `tools.umbrae.private.register`
  and `unregister` (it syncs the owner's private space on its own
  attestation), `requestFollow`, `withdrawRequest`, `unfollow`,
  `listRequests` (with the approvals an unfollow left behind), `getAccess`
  and `getAdmitting`, and answers `checkAccess` for private spaces: write
  only for an account that passes the owner's rules. The rules use the
  owner's approvals, public follows and blocks from the AppView, and
  hidden blocks; an input it can't get, and `#list`, grant nothing.
  It serves the private read surface (`getRecords` in either URI form,
  `listRecords`, `listInteractions`, `getPostThread`, `getBlob`): each
  record decided by the owner's rules for the viewer, with references it
  can't follow removed and block notices where only a block hides one.
  `getTimeline` merges the posts and reposts of the private accounts that
  feed the caller (itself, and those it may see and follows). Its
  notifications include private spaces: likes, reposts, replies, quotes
  and mentions shown by each space's rules, follow requests to the owner,
  and approvals to the follower while it follows.
- `tools.umbrae.private.move {direction}` moves the signed-in account's
  posts (with their gates), reposts and likes between its public repo and
  its private space at the same keys, up to 200 records a call (posts
  newest first, then reposts, then likes). Each record is written to the
  other side before its source is deleted; a record the other side
  refuses stays, is listed in `refused`, and later calls pass it by.
  Going public keeps what stays private and rewrites the owner's
  references to their public form. Full-access sessions only.
- The Umbrae app answers `tools.umbrae.feed.getFeedSkeleton` for its
  communities' feed generators that name it: the community's posts the
  viewer may see, newest first, or only its video posts for a video feed.
- The Umbrae app serves community posts: `getTimeline` (one community or
  all the caller's, posts and reposts), `getFeedPosts` and `getRecords`,
  as post views with the community's counts, reply context (roots derived
  along the parents it holds, with placeholders and block notices),
  quotes, the viewer's like, repost and reply state, feeds and reply
  gates. A root's threadgate refuses replies at display time, and the
  replies it hides are shown only to their authors (they still count).
  A `!takedown` in a writer's space by its authority or the community's
  named labeler hides the record from everyone; the labeler's other
  in-space labels are served on post views.
  `getPostThread` serves a post with its ancestors and replies, keeping a
  thread's shape with placeholders, and `listInteractions` a post's
  replies, quotes, likes and reposts, with block notices for replies and
  quotes only a block hides. The app keeps each post's derived root after
  the post goes, so a reply under a deleted parent stays under its real
  root's gate.

### Security

- Requests for Umbrae's methods (`com.atproto.space.*`,
  `com.atproto.memberspace.*`, `com.atproto.managedspace.*`) are never
  forwarded to another service. One Locus has no handler for answers 501
  `MethodNotImplemented`, with or without an `atproto-proxy` header.
  Before, they went to the AppView, so their Umbrae records and
  credentials could have left the server.
- Umbrae 0.12.0, on the k256/p256 0.14 crates: spaces' KEM keys, space
  credential keys and the Umbrae app's client key run on the fixed
  constant-time code for crypto-bigint's timing advisory
  (RUSTSEC-2026-0387).

## [0.2.0] - 2026-12-03

### Added

- Cairn labelers can be registered with `aurora-locus cairn add <did>`
  (`list`, `set-cap`, `remove`; the `moderation.cairn_labelers` setting on
  the console's Moderation page), or with the "Trust this cairn" checkbox
  on the moderation and report service DID cards, which moves the trust
  when the DID changes. A registered cairn creates its labeler
  accounts with `app.nearhorizon.locus.createLabelerAccount`, without an
  invite code, up to its cap (5 unless set). The labeler's DID still proves
  it owns the account, as `createAccount` requires for an existing DID.
  `app.nearhorizon.locus.getLabelerAccess` tells a cairn whether it is
  registered and how many accounts it has left. After each account, Locus
  calls the cairn's `tools.cairn.labeler.notifyAccountCreated`, so it can
  spot an account it didn't ask for.
  `app.nearhorizon.locus.deleteLabelerAccount` deletes an account the cairn
  created, as `deleteAccount` does but with no password or email token.
  Each cairn's requests can be pinned to a key of its own (`cairn add
  --key`, `cairn set-key`): its tokens are then checked against that key
  alone, never its DID document, and bind each request body with
  `bodyHash`. Until a key is pinned, tokens must come from the cairn's
  `#atproto_labeler` service and its label key. Every token works once and
  lives at most five minutes.
  Accounts a cairn creates are managed by it: no password, and no sign-in
  of any kind (password, app password, OAuth, refresh, email or password
  changes) once activated. The cairn writes their labeler and profile
  records and report reasons (`app.nearhorizon.locus.putLabelerRecord`,
  `deleteLabelerRecord`)
  and uploads their images (`uploadLabelerBlob`), and Locus reports each
  write back through `tools.cairn.labeler.notifyRecordWritten`. `aurora-locus
  cairn manage` locks an older account to its cairn; `cairn release`
  unlocks one. A cairn also writes and deletes the account's verifications
  (`app.bsky.graph.verification`) and badges
  (`app.nearhorizon.verification.badge`), each at a TID it picks.
- A `createReport` proxied for an OAuth session carries the session's
  client in the service JWT's `client_id` claim, so a labeler can take
  reports only from the apps it chooses. Password sessions and other
  proxied methods leave it out.

### Changed

- The console and portal are easier to move around: nested pages show a
  breadcrumb trail and a link back up, saves return to the card they were
  made in, and a failed action shows its whole page with the problem
  instead of an empty one. Saving in a card now updates that card in place
  without reloading the page (the built-in script, with its integrity
  hash); removals ask first. Every form still works without JavaScript.

### Security

- lettre 0.11.25 (SMTP reply injection, dot-stuffing and quoted-address
  fixes: RUSTSEC-2026-0560 to 0565) and url 2.5.9 (RUSTSEC-2026-0592).
  RUSTSEC-2026-0620 (curve25519-dalek's AVX-512 backend) is ignored: that
  backend builds only on a nightly compiler, never in Locus.

## [0.1.3] - 2026-11-12

### Added

- Email setup asks who your email provider is. Resend, SendGrid, Mailgun,
  Postmark, Amazon SES and Brevo need only the credentials the provider
  gives you; "Other" takes an SMTP server's host, port, security, username
  and password; a whole SMTP URL still works. In the setup wizard, the
  console's Email page and `aurora-locus setup`. Each is stored as the
  SMTP URL, so `PDS_EMAIL_SMTP_URL` works as before. For servers whose host
  blocks the usual mail ports (25, 465, 587), a box uses the provider's
  alternate port, and a server that can't be reached on a usual port gets
  a message suggesting it.

## [0.1.2] - 2026-11-11

### Changed

- The pinned toolchain and minimum Rust version are now 1.94.1
  (`rust-toolchain.toml`, `rust-version`, the Dockerfile's build image), so
  the AWS SDK can move to current releases.

### Security

- The AWS SDK (S3 and KMS) is updated, which takes `aws-smithy-json` to
  0.65.1 (unbounded recursion while skipping unknown JSON keys) and `lru` to
  0.18.5 (`IterMut` invalidating an internal pointer). Locus only uses the SDK
  as a client of the operator's own S3 and KMS endpoints, so neither was
  reachable by other users.

### Fixed

- A `getRepo` CAR stays complete when a commit lands while it streams. A
  stream larger than one page (1,000 blocks) left out blocks the commit
  dropped, so the CAR failed verification (a missing block): relay backfills
  and exports of active accounts were hit. A stream now sends every block
  live when it started (by the database's clock), and block GC keeps dropped
  blocks for 70 minutes, not 10, to outlast the longest stream
  `sync.get_repo_timeout_ms` allows. A stored CID that doesn't parse now
  ends the stream with an error instead of being skipped.
- A fresh install at a hostname relays already follow (replacing an
  earlier PDS there) now reaches them. Its events were numbered from 1
  again, below the cursor relays resume from, so they never saw the new
  accounts. Before numbering its first event, a fresh install now asks each
  crawler for its last seq from the hostname (`getHostStatus`) and starts
  above it plus `sync.restore_seq_margin`, as a restore does.
- The prune job's total counts the OAuth rows it removes (they were added to
  a count nothing read).

## [0.1.1] - 2026-11-08

### Changed

- The Docker stack, the installer and the Helm chart use the published image
  (`ghcr.io/dollspace-gay/aurora-locus`) instead of building one: compose
  defaults to `:0.1`, the installer pulls, and the chart's `image.repository`
  defaults to it at the chart's version. `deploy/docker/compose.build.yaml`
  builds from the checkout (`LOCUS_BUILD_FROM_SOURCE=1` for the installer).
  The Docker, Kubernetes and operations guides say so.
- proto-blue is pinned to `dollspace-gay/proto-blue` `main` at the merge of
  its lazy-MST and k256 0.14 pull request (`52d4b2b`), the same code as the
  commit pinned before, instead of the fork's branch. The README links to it.

### Added

- `aurora-locus repair tombstone <did>` (`admin.identity.tombstone`):
  tombstones the did:plc of an account that's already gone, under the same
  limits as the delete-time tombstone (the document names this PDS and lists
  a rotation key it holds). Refused while an account holds the DID.

### Fixed

- With `accounts.tombstone_plc_on_delete` on, deleting an account now
  tombstones its did:plc. The deletion's cleanup removed the queued
  tombstone along with the account's other rows, usually before the
  identity repair job reached it, so nothing was sent.
- The identity repair job logs each retry (the DID, the attempt and the
  error), not only a dropped repair.

## [0.1.0] - 2026-11-08

The first release: a production Rust atproto PDS built on proto-blue, with
kryphocron built in.

### Added

- Cargo workspace in `aurora-locus/` with the crate layout for 0.1, pinned to
  proto-blue (`skydeval/proto-blue` at `7a3fb57`), kryphocron 0.4.5 and
  kryphocron-lexicons 0.3.5. Rust 1.88.
- `aurora-locus version` command.
- Bootstrap configuration from `locus.toml`, `LOCUS_*` variables and the
  reference PDS's `PDS_*` variables, including its SSRF-protection and
  dev-mode rules.
- Storage with SQLite and Postgres backends: embedded migrations, and a node
  refuses to start against a database schema newer than it knows.
- Runtime settings stored in the database, validated, audited and applied
  live on every node (Postgres `NOTIFY` plus a 5-second poll).
- Env values for runtime settings seed them at first boot and apply again
  when they change, once every live node agrees.
- Fenced leases for singleton jobs: a node that loses its lease can't commit.
- `aurora-locus serve` starts a node: opens and migrates the database, keeps a
  persistent node id, claims a TID clock id, applies env values, follows live
  settings (including the log level) and shuts down cleanly on SIGTERM.
- Job run bookkeeping (last run, last success, next run, last error).
- Repo engine: every record write is one transaction covering the MST
  blocks, the repository root, the record index and the `#commit` outbox
  event. The MST loads lazily from stored blocks, so a write reads only the
  paths it changes. Writes are checked in order against the record index
  (swapCommit and swapRecord, and create/update/delete conflicts return 400
  rather than 500). Every commit verifies, from the changed nodes alone, that
  the tree changed exactly as the writes say before anything is stored.
- Commits are signed v3 commits with `prev: null`; revs strictly increase per
  repository, even across clock steps.
- `#commit` events carry `since`, `prevData`, per-op `prev`, and a CAR with
  the commit, new MST nodes, written records and covering proofs, so
  consumers can check every op; writes whose event would exceed 2 MB are
  refused.
- Reference-counted repo blocks, collected by a leased GC job once
  unreferenced for 10 minutes.
- Encrypted key store: every stored secret and account signing key is sealed
  with XChaCha20-Poly1305 under one master key per install (from a file or
  `LOCUS_MASTER_KEY`). The key's id and a MAC are recorded in the database;
  a node with a different key refuses to start, and every secret write checks
  the key again. A file key is generated only on a fresh single-node SQLite
  install with a persistent data dir.
- did:plc operations: build, sign and verify operations and tombstones, derive
  a DID from its genesis operation, and read and write the PLC directory's
  JSON form, checked against real directory data. Operations locus signs are
  validated first (did:key rotation keys and verification methods, at://
  `alsoKnownAs`, http(s) service endpoints).
- Handle rules as the reference PDS: normalization and syntax, disallowed
  TLDs, the first-label length and no-dot rules on the PDS's own handle
  domains, the reference's reserved names plus operator-entered ones, and the
  reference's slur filter.
- Accounts, sessions, app passwords and invite codes in the database, with
  handle and email uniqueness across every account (a clash is "Handle
  already taken" / "Email already taken", never a server error).
- Legacy sessions with the reference's token shapes (HS256 access and
  refresh JWTs) but checked against the database on every request: logout,
  app-password revocation and takedown take effect on the next request.
  Refresh rotation keeps the reference's 2-hour replay grace. Passwords and
  app passwords are hashed with Argon2id.
- HTTP server on `serve`: `describeServer`, `createAccount` (did:plc), the
  session endpoints (`createSession`, `getSession`, `refreshSession`,
  `deleteSession`), app passwords (create, list, revoke), `resolveHandle` for
  local handles, `/.well-known/atproto-did` on handle hosts, the service's
  `/.well-known/did.json`, and `/xrpc/_health`. Errors use the XRPC
  `{error, message}` shape and the reference's error names.
- Account creation writes the account, its signing key, the invite use, the
  `#identity`, `#account`, `#commit` and `#sync` events, the empty repository
  and the first session in one transaction, after the PLC directory accepts
  the genesis operation; if the transaction fails, the new DID is tombstoned.
- Server secrets (JWT secret, app-password pepper, PLC rotation key, service
  signing key) are generated on first boot and kept in the key store;
  `PDS_JWT_SECRET` and `PDS_PLC_ROTATION_KEY_K256_PRIVATE_KEY_HEX` are
  imported when set.
- PLC rotation keys are held by role (current, pending, secondary). Every
  op locus signs uses the held key the account's PLC document lists first,
  and locus records which held keys each account's document lists.
- `com.atproto.identity.updateHandle`, for did:plc and did:web accounts and
  for handles on other domains (verified by DNS or HTTPS). On did:plc the
  PLC op goes first; if anything after it fails, or the directory's answer
  is unclear, a repair job finishes the change. The same job tombstones the
  DID of a sign-up that failed after its DID was registered.
- did:web accounts: `createAccount` with `locusDidMethod: "web"` (or the
  `accounts.default_did_method` setting) creates `did:web:<handle>`, whose
  document locus serves on that host and updates on handle changes. A
  did:web host stays tied to its DID: no other account can take it as a
  handle, nor the PDS hostname.
- `resolveHandle` resolves handles elsewhere on the network: DNS
  (`_atproto` TXT, with the reference's backup nameservers setting) raced
  against HTTPS, with a shared cache (10 minutes for a hit, 1 minute for a
  miss). DID documents are resolved through a cache shared by every node
  (`PDS_DID_CACHE_STALE_TTL`, `PDS_DID_CACHE_MAX_TTL`).
- Outbound requests to user-influenced URLs go through an SSRF-safe client,
  as the reference's: HTTPS and public unicast addresses only (checked when
  connecting), no redirects, 512 KB responses, and no IP-literal hosts or
  forbidden domains for documents and handle lookups.
  `PDS_DISABLE_SSRF_PROTECTION` and local dev mode relax it as the
  reference does.
- Email over SMTP (`smtp://` with STARTTLS when offered, or `smtps://`).
  SMTP URLs are kept in the encrypted key store; `PDS_EMAIL_SMTP_URL`,
  `PDS_MODERATION_EMAIL_SMTP_URL`, `PDS_EMAIL_FROM_ADDRESS` and
  `PDS_MODERATION_EMAIL_ADDRESS` are read as the reference reads them. A
  sender works once its connect-and-auth check passes; until then, features
  that need email say "Email is not configured on this server" instead of
  pretending to send.
- `requestEmailConfirmation`, `confirmEmail`, `requestEmailUpdate`,
  `updateEmail` (including turning email sign-in codes on and off),
  `requestPasswordReset` and `resetPassword`, with the reference's
  `XXXXX-XXXXX` tokens (15 minutes, one per account and purpose, stored as
  keyed hashes). `requestPasswordReset` answers the same whether or not the
  address has an account. A password reset ends every session.
- Email sign-in codes: `createSession` asks for `authFactorToken`
  (`AuthFactorTokenRequired`) when the account has them on, except for app
  passwords, as the reference.
- `getRecommendedDidCredentials`, `requestPlcOperationSignature`,
  `signPlcOperation` and `submitPlcOperation`, as the reference (an emailed
  code to sign; a submitted op must keep the current PDS rotation key, this
  PDS, the account's signing key and handle). `signPlcOperation` also
  checks the fields it signs: did:key rotation keys and verification
  methods, typed http(s) services, `at://` names.
- `deactivateAccount` (with `deleteAfter`), `activateAccount`,
  `checkAccountStatus`, `requestAccountDelete` and `deleteAccount`.
  Activation checks the DID document as the reference (this PDS's
  endpoint, the account's signing key, the current PDS rotation key) and
  emits `#account`, `#identity` and `#sync` together. Deactivating a
  taken-down account keeps the takedown.
- Account deletion runs as a resumable job: the first step marks the
  account deleted, ends its sessions and emits `#account deleted`; batches
  then remove its repository, sessions, app passwords, invites and keys,
  and the account row last, freeing its handle and email. A node that
  stops mid-way leaves the job to another. A deactivated account is
  deleted once its `deleteAfter` passes.
- `getServiceAuth`, and service-JWT checks for requests from users'
  services (signature against the issuer's DID document, refreshed once on
  a mismatch; audience; method), as the reference.
- Migrating an account in: `createAccount` with an existing `did` and a
  service JWT from it. The account starts deactivated and emits nothing
  until `activateAccount` finds its DID document pointing here.
- did:plc documents are fetched from the configured PLC directory through
  the operator client (so a local directory on plain HTTP works);
  did:web documents go through the SSRF-safe client.
- `getAccountInviteCodes`, with accounts earning codes on an interval as
  the reference (`PDS_INVITE_INTERVAL`, `PDS_INVITE_EPOCH`; at most 5 unused;
  admin-gifted codes don't count). `checkSignupQueue` answers activated.
  `describeServer` reports `phoneVerificationRequired: false`.
- Routing by host: the PDS hostname and internal names (`localhost`, IP
  addresses, single-label names, the `http.internal_hosts` setting) get
  every route; handle hosts and hosted did:web hosts get only their
  `/.well-known` documents; health answers on any host; other names get
  404.
- Disposable email addresses are refused at sign-up and email change, with
  the reference's list (`scripts/update-disposable-domains.sh` refreshes
  it) plus the operator's `accounts.disposable_email_domains`.
- Record validation against the reference's curated known-schema list
  (217 lexicons, vendored by `scripts/vendor-lexicons.py`) and the
  `tools.kryphocron.*` lexicons, as the reference: `validate: false` skips
  it, unset validates known types and accepts unknown ones, `true` refuses
  unknown ones. `$type` must match the collection, record keys must match
  the schema's key type and pass the slur filter, records are strict data
  model (no floats, safe integers), and legacy blob refs are refused.
- Record endpoints: `createRecord`, `putRecord`, `deleteRecord`,
  `applyWrites` (up to 200 writes), `getRecord`, `listRecords` and
  `describeRepo`, as the reference: an identical `putRecord` and a
  `deleteRecord` of a missing record commit nothing, and `createRecord`
  replaces the account's earlier follow, block, like or repost of the same
  subject in the same commit.
- Blobs: `uploadBlob` (streamed; a sniffed MIME type wins over the request's,
  as the reference; `PDS_BLOB_UPLOAD_LIMIT`, default 300 MiB; user
  credentials or service auth), `getBlob` and a `/blob/<did>/<cid>` alias
  with `Range` support and the reference's safety headers. Stored on disk
  under the data directory, each copy under its own key, written atomically
  and verified against its CID when copied.
- Records that reference blobs are checked in the commit: the blob must be
  uploaded and not taken down, with the same MIME type and size
  (`BlobNotFound`, `InvalidMimeType`, `InvalidSize`). The first reference
  makes a blob permanent; removing the last one starts a grace period.
  Unreferenced blobs are collected (uploads never used after 6 hours,
  dropped blobs after an hour), and their bytes are deleted after a further
  grace so reads in flight finish. Account deletion removes the account's
  blobs too.
- Live request and record limits: 2,000,000-byte bodies for record writes
  (the reference allows 1,000,000), 150 KB for other JSON bodies, and
  1.1 MB per record (`limits.*` settings).
- The firehose: `com.atproto.sync.subscribeRepos` on every node. A leased
  sequencer moves events from the outbox (written in the same transaction
  as each change) into a numbered log with gapless seqs, so a consumer can
  never skip an event that commits late. Cursors backfill from the log and
  switch to live; a cursor ahead of the log gets `FutureCursor`, one behind
  retention `#info OutdatedCursor` and the oldest retained event; a
  subscriber too far behind gets `ConsumerTooSlow`. WebSocket pings every
  30 s keep proxies from cutting idle subscribers.
- Event retention (`sync.retention_hours`, default 72) and removal of a
  deleted account's earlier events (after
  `sync.deleted_history_preservation_days`, default at once).
- Crawler notification: `requestCrawl` to each relay in `sync.crawlers`
  (`PDS_CRAWLERS`) on new events, at most every 20 minutes each, with a
  call inside the window scheduled rather than dropped.
- Sync reads: `getRepo` (streamed as a CAR, all live blocks or those since
  a rev), `getRecord` (the record with its proof, or a proof of absence),
  `getBlocks`, `getLatestCommit`, `getRepoStatus`, `listRepos`,
  `listBlobs`, and the deprecated `getHead` and `getCheckout`. A
  taken-down, suspended or deactivated repo is refused to everyone but its
  owner (`RepoTakendown`, `RepoSuspended`, `RepoDeactivated`);
  `getRepoStatus` always answers.
- Repository writes are refused (retryable `RepoWriteBlocked`) while a
  deletion holds the account.
- `importRepo`: the uploaded CAR (up to `limits.import_size`, 1 GB) is
  applied as a diff onto the account's repository by a resumable job. The
  upload is streamed and checked (CIDs against bytes, one root, the
  account's DID, a bounded tree walk that refuses a node referenced twice,
  keys out of order or on the wrong layer, and missing blocks); blocks the
  CAR leaves out are taken from the current repository. The import is
  re-signed with a fresh rev and emits `#sync` for an active account; a
  commit not signed by the account's current key is accepted and noted. Any
  failure before the new root is in place rolls back completely; after it,
  the job only finishes. Writes are blocked until the job ends.
  `accounts.accept_imports` (`PDS_ACCEPTING_REPO_IMPORTS`) turns imports off.
- `listMissingBlobs`, and uploads of a blob records already reference are
  made permanent at once.
- `app.nearhorizon.locus.account.getImportStatus`: the account's latest
  import, its phase and progress, and why it failed.
- Pipethrough: XRPC methods without a local handler go to another service,
  as the reference. `atproto-proxy` picks the service; otherwise moderation
  methods go to the moderation service, `createReport` to the report
  service, and the rest to the AppView (`PDS_BSKY_APP_VIEW_*`,
  `PDS_MOD_SERVICE_*`, `PDS_REPORT_SERVICE_*`). Requests carry a service
  token from the account and the reference's forwarded headers; responses
  stream back with its headers. Upstream errors keep their status and
  name (500 becomes 502), an unreachable service is 502 `UpstreamFailure`.
  Account-management methods are never proxied, and chat needs full access
  or a privileged app password. Targets named by `atproto-proxy` are held
  to the SSRF rules. Timeouts, response size, HTTP/2 and retries follow the
  reference's `PDS_PROXY_*` settings.
- `getRecord` for a repo not hosted here is answered by the AppView.
- Preferences: `app.bsky.actor.getPreferences` and `putPreferences` with
  the reference's rules (a write replaces the `app.bsky` namespace,
  personal details only with full access, a derived `declaredAgePref`,
  moderation-service reads by `did`). Served even before an AppView is
  configured; piped through when `atproto-proxy` names another service.
- Read-after-write: the requester's own `getProfile`, `getProfiles`,
  `getTimeline`, `getAuthorFeed`, `getActorLikes` and `getPostThread`
  include records written here that the AppView hasn't seen yet (from its
  `atproto-repo-rev`), with `Atproto-Upstream-Lag`; a just-written post's
  thread is built locally when the AppView doesn't have it.
  `appview.cdn_url_pattern` (`PDS_BSKY_APP_VIEW_CDN_URL_PATTERN`) builds
  their image URLs.
- Rate limits, on by default (the reference's package default is off): a
  global per-IP bucket on XRPC requests (`getRepo` has its own), the
  reference's per-endpoint buckets (login by identifier and IP, account
  creation, password reset, email requests, handle changes, uploads,
  account deletion) and repo-write points per account (create 3, update 2,
  delete 1). `RateLimit-*` headers on responses; 429 `RateLimitExceeded`
  with `Retry-After`. Counters in each node or in the database (shared by
  every node; the default on Postgres). Bypass by `x-ratelimit-bypass`
  (`PDS_RATE_LIMIT_BYPASS_KEY`) or by address, with CIDR ranges honored
  (`PDS_RATE_LIMIT_BYPASS_IPS`).
- The client IP comes from `X-Forwarded-For` / `Forwarded` only when the
  connection is from a trusted proxy (`http.trusted_proxies`,
  `LOCUS_TRUSTED_PROXIES`; loopback by default).
- Firehose connections are limited per node and per client IP
  (`sync.max_subscribers`, `sync.max_subscribers_per_ip`).
- CORS as the reference (any origin, preflights answered), and
  `Cache-Control: private` with `Vary: Authorization` on authenticated
  responses.
- A request deadline (`http.request_deadline_ms`, 60 s): a request that
  outlasts it gets a retryable 503. Uploads, imports, repo exports, blobs
  and the firehose have their own caps instead.
- `app.bsky.feed.getFeed` asks the feed generator with a token for it, and
  `registerPush`/`unregisterPush` go to the AppView or the named push
  service.
- Access tokens are checked for the scopes each endpoint allows, as the
  reference: takendown and signup-queued sessions only reach the endpoints
  meant for them.
- OAuth authorization server, as the reference: server and resource
  metadata, JWKS, pushed authorization requests, the authorization code
  grant with PKCE, refresh tokens (rotated on use; a replayed refresh token
  revokes the grant) and revocation. Every token is bound to a DPoP key,
  with server nonces and a replay check shared by every node.
- OAuth clients: discoverable client metadata (fetched under the SSRF
  rules and cached), loopback clients for development, and
  `private_key_jwt` client authentication. `oauth.trusted_clients`
  (`PDS_OAUTH_TRUSTED_CLIENTS`) names trusted clients, which may use
  silent sign-on as in the reference.
- Granular OAuth scopes (`repo:`, `blob:`, `rpc:`, `account:`, `identity:`,
  `transition:*`), and `include:` permission sets resolved from published
  lexicons. Every endpoint checks an OAuth token's scopes as the
  reference; a missing scope is 403 `ScopeMissingError`.
- OAuth sign-in pages: sign in (with the email code when email 2FA is on,
  skipped on a device the account used in the last 30 days), pick a
  remembered account, and approve or deny the requested permissions.
  Forms are protected by a CSRF token and same-origin checks; pages send a
  strict Content-Security-Policy. Responses follow the request's
  `response_mode` (query, fragment or form post).
- Password resets and account deletion revoke the account's OAuth grants.
- Kryphocron: every `tools.kryphocron.*` record write is checked against
  the kryphocron registry (unregistered collections are refused) and its
  host rules (TID keys; a private post's `audienceList` and
  `publicCompanion` point into the writer's repo; a threadgate's key is
  its post's and its list rules name `app.bsky.graph.list` lists).
- The private tier needs an AppView and `kryphocron.private_tier_enabled`
  (else `UnsupportedNamespace`), and the AppView's permission for the
  account, asked with `app.nearhorizon.actor.getMembership` as the account
  and cached for its `validForSecs` (else `Forbidden`). If the AppView is
  unreachable, its last answer stands. An operator can block an account
  locally. Deletes are never gated.
- Private posts are stored encoded: plaintext submissions are encoded with
  laquna (`laquna/0.2`); pre-encoded ones are decoded (bounded) to check
  their content, then re-encoded. `embedBlobs`, `mentionDids`, `quote` and
  `mediaKinds` are always derived from the content. Plaintext is never
  stored, logged or sent.
- `tools.kryphocron.feed.createPostPrivate`, `updatePostPrivate` (changes
  only the audience; the encoded content is kept byte for byte) and
  `deletePostPrivate`; `createRecord`, `putRecord` and `applyWrites` run
  the same checks for kryphocron collections.
- Rotation: a new generation every `kryphocron.rotation_period_days` (60;
  30–90), shared by every node. A leased job re-encodes private posts
  under it in batched commits that never overwrite a concurrent write,
  spread over the period and limited by
  `kryphocron.rotation_max_commits_per_minute`. Imported plaintext posts
  are encoded on the next pass; records that can't be decoded are flagged
  and skipped.
- Kryphocron audit events are stored, with correlation ids keyed by an
  install secret, and kept for `kryphocron.audit_retention_days` (365).
- Private audiences are kept off the network: never in a repo, the
  firehose or a CAR, readable only by their owner. Locus keeps a hidden
  copy of the AppView's audiences, refreshed by polling (within
  `kryphocron.prism_call_budget`) and on use; a private post naming an
  audience the copy lacks refreshes it first.
- `tools.kryphocron.policy.manageAudience` and `deleteAudience`, and
  `createRecord`/`putRecord`/`deleteRecord`/`applyWrites` on the audience
  collection, write through to the AppView, which mints audience keys.
  Locus applies the AppView's checks first (modes, at most
  `kryphocron.audience_max_members` members and
  `kryphocron.audience_max_per_account` audiences). Deletes are never
  gated. A create whose answer never comes is matched to the audience it
  made, never retried blindly.
- During an AppView outage the copy is the authority: audiences can be
  created (with locus-minted keys), edited and deleted, posts and replies
  keep working where the copy can answer, and the account's proxied
  `app.nearhorizon.private.*Audience` calls are answered locally. When the
  AppView is back, queued edits are synced (the newer `updatedAt` wins),
  outage audiences are created there, and posts naming them are re-pointed
  to the AppView's URI.
- `tools.kryphocron.actor.participatePrivate`: a private reply under the
  parent's audience, refused (always the same `Forbidden`) unless the
  writer is in it, neither side blocks the other, and the root's
  threadgate allows it. Membership is answered from the copy for list
  audiences and by the AppView for the others.
- `app.nearhorizon.locus.audience.getMembershipAssertion`: short-lived
  signed assertions that the asker is in an audience owned here, signed
  with a dedicated `#kryphocron_audience` key; locus verifies them from
  other hosts when one of its accounts replies under their audiences.
- Uploads go through a scanner when one is configured (`blobs.scanner`,
  an HTTP webhook at `blobs.scanner_url`). A match is refused, kept and
  queued for review. When the scanner is down, `blobs.scan_unavailable`
  refuses uploads or stores them to scan later.
- The private media gate (`kryphocron.private_media_gated`, off; needs a
  scanner): media only private posts use is served only to the owner,
  audience members and `kryphocron.media_trusted_services`, never cached;
  to anyone else it looks like a missing blob.
- Operators, separate from atproto accounts, with roles owner, admin,
  moderator and viewer, and API tokens. Every admin method has a minimum
  role; every operator and moderation action goes to the audit log.
- The reference admin API: `com.atproto.admin.getAccountInfo(s)`,
  `getSubjectStatus` and `updateSubjectStatus` (takedowns of accounts,
  records by URI whatever the CID, and blobs; they apply on the next
  request, and an account takedown ends its sessions and OAuth grants and
  emits `#account`), `sendEmail` (through the moderation sender),
  `deleteAccount`, `updateAccountPassword`/`Email`/`Handle`, the invite
  methods and `server.createInviteCode(s)`, plus `searchAccounts`. The
  `admin:<password>` Basic auth (`PDS_ADMIN_PASSWORD`, otherwise
  generated; `admin.basic_auth_enabled` turns it off) counts as admin, and
  the moderation service gets the reference's mod-service access. Admin
  credentials read taken-down repos through the sync methods.
- Locus operator methods under `app.nearhorizon.locus`, by role:
  settings, the audit log, jobs, import status and kryphocron status
  (viewer); the private-tier block and the scanner review queue
  (moderator); changing settings and starting a rotation generation
  (admin); operators and API tokens (owner); and `describeCapabilities`.
- A server-rendered web UI with no scripts and a strict Content Security
  Policy: one stylesheet of tokens, bundled fonts (Atkinson Hyperlegible,
  IBM Plex, JetBrains Mono), light, dark or the device's choice, four
  colour schemes, and a page shell with a sidebar. Its design comes from
  Horizon-Prism's admin UI.
- First-run setup: until it completes a node serves only the setup wizard,
  health and `/tls-check` (for the bootstrap hostname), behind a one-time
  token printed to the log and written to `<data>/setup-token`. The wizard
  covers the hostname, storage, proxy and TLS, handle domains (suggesting
  the parent's wildcard and reserving the domain's existing subdomains and
  the PDS's own label), the first operator, email with a test message,
  network services, private posts and keys, then runs checks (DNS,
  reachability through the public URL, Cloudflare's SSL mode, upload caps)
  whose warnings must be accepted. `aurora-locus setup` asks the same
  questions at a terminal, `--config setup.toml` takes them from a file,
  and `LOCUS_SETUP_AUTO=true` builds them from env. Completion is one
  transaction, so two nodes can't both apply it; every node then restarts
  into service on its own.
- The operator console at `/admin`: sign-in with a password and a TOTP
  code app (codes work once; idle and absolute session limits; a fresh
  password and code before managing operators or deleting accounts), and
  pages for Home, accounts, invites, operators, moderation, scanning,
  private posts, identity, network services, email (SMTP and a delivery
  test), proxy and TLS (with a DNS check), limits, storage, jobs, the audit
  log (filters and a JSON-lines export), this node's recent log lines, and
  every setting. Each operator chooses their own appearance. Console forms
  call the admin API as the signed-in operator, so its roles, checks and
  audit entries apply.
- The account portal at `/account` (`portal.enabled`, on): sign-up and
  sign-in (with email sign-in codes; app passwords are refused), handle,
  email confirmation and change, sign-in codes, password reset, app
  passwords, connected OAuth apps, a repo download, the DID document and a
  PLC recovery key, guidance for moving an account here, deactivation and
  deletion. A portal sign-in is an ordinary account session, so a password
  change ends it.
- OAuth sign-up: `prompt=create`, or "Create an account" on the sign-in
  page, makes an account and continues to consent.
- Branding (console): a draft theme with colours for light and dark
  (each checked for contrast before publishing), a logo, favicon,
  backgrounds, links, a bundled or uploaded font, corner and spacing
  presets, page text and custom CSS (parsed and re-serialized, rules and
  `@media` only, `url()` limited to uploads). Published versions are kept
  and can be put back. The OAuth sign-in and consent pages take only the
  checked variables, never custom CSS or uploaded fonts. Uploads are
  type-checked by their bytes and collected a week after no version uses
  them; emails carry the theme's footer.
- `identity.reserved_handles`, `deploy.proxy_mode` and
  `admin.session_idle_minutes` settings.
- The admin socket (`<data>/admin.sock`, mode 0600; root or the service's
  own user, checked by peer credentials, as the owner) and the CLI's online
  commands over it, or over HTTP with `--url` and `--token`: `status`,
  `account`, `invite`, `settings` (including export and import),
  `operator`, `moderation`, `crawl request`, `jobs list`, `kryphocron`,
  `call` for any XRPC method, and `healthcheck`.
- Health: `/xrpc/_health` answers 503 when the database doesn't,
  `/healthz` (liveness) and `/readyz` (database and blob store).
- `/tls-check?domain=` approves certificates only for the PDS hostname,
  hosted did:web hosts and existing handles.
- Cloudflare mode (`deploy.proxy_mode`, env `LOCUS_PROXY_MODE`): the
  client is `CF-Connecting-IP` only when the hop before the trusted proxy
  is one of Cloudflare's ranges (bundled, refreshed daily).
- `aurora-locus deploy caddyfile` prints a Caddyfile for on-demand
  certificates, a DNS-01 wildcard or Cloudflare's origin certificate, every
  variant with `strict_sni_host`.
- Direct TLS (`LOCUS_TLS=true`): locus serves HTTPS itself with ACME
  certificates (Let's Encrypt by default) ordered on demand for names
  `/tls-check` approves, the PDS hostname's at start, renewed after 60
  days; port 80 answers HTTP-01 challenges and redirects to HTTPS.
- Deployment files in `deploy/`: a multi-stage image running as a non-root
  user (with `goat`), a compose file with Caddy at a fixed address on its
  own network and locus published on localhost only, a Caddy image with
  DNS provider modules, an installer for a fresh server, a hardened
  systemd unit, and notes for Caddy, nginx, Traefik and HAProxy.
- S3-compatible blob storage (AWS, R2, B2 and similar, with a custom
  endpoint and path-style addressing) from the reference's
  `PDS_BLOBSTORE_S3_*` variables, with an optional separate bucket for
  gated media. A new install with a bucket configured stores its blobs
  there; large uploads go up in parts and appear only once complete.
- Blob bytes follow their state: private-only media moves to the gated
  store while the media gate is on (and back when it's switched off or a
  public record uses it), and taken-down or scanner-matched blobs move to
  quarantine (and back when the takedown is reversed or the match cleared).
  A background job catches any move a crash or a gate switch left.
- Key backups (`aurora-locus keys backup --out <file>`, and a download in
  setup): every stored secret, every account signing key and the PLC
  rotation keys' roles, encrypted under a passphrase (Argon2id,
  XChaCha20-Poly1305), streamed in frames that can't be reordered, cut
  short or mixed between backups unnoticed. The CLI reads each backup back
  before keeping it; `--passphrase-file` serves scheduled backups.
- `aurora-locus keys show`: the master key, service key and PLC rotation
  keys, the last key backup, and how many accounts' documents list the
  current key, only an older one, or none.
- Changing the PDS's PLC rotation key (`keys set plc-rotation-key
  --generate | --file`, or a changed `PDS_PLC_ROTATION_KEY_*` value): the
  new key is pending until a key backup holds it (or
  `--acknowledge-no-backup`); the previous key stays as a secondary
  signer for accounts whose documents list it. `--discard-pending` and
  `keys drop-plc-key` remove a key only after checking no account's
  document still needs it. Key changes need the operator's password and
  code over HTTP, or a typed confirmation over the socket, and are
  audited. Every node reloads its keys within seconds of a change.
- A background scan records which held PLC rotation keys each account's
  document lists, after a key becomes current and daily while an older
  key is held.
- `keys set jwt-secret` and `keys set dpop-secret` (read from a file or
  stdin; only a fingerprint is audited), and `keys rotate-service-key`. A
  changed `PDS_JWT_SECRET` or `PDS_DPOP_SECRET` is ignored with a warning
  that names the command.
- `keys rotate-account <did>… [--file]` and `identity publish <did>…
  [--file]`, the reference's `rotate-keys` and `publish-identity`
  scripts: the first points each account's PLC document at its stored
  signing key and announces `#identity` and a fresh commit's `#sync`.
- `keys import <backup>`: adds the PLC rotation keys this PDS lacks as
  secondary signers, and restores an account's signing key from the
  backup where its live DID document lists that key and not the stored
  one (with a fresh commit and `#sync` for active accounts); it reports
  accounts whose documents list neither.
- AWS KMS (or a compatible service, `LOCUS_KMS_ENDPOINT`): a master key
  from KMS (`LOCUS_MASTER_KEY_SOURCE=kms`, `LOCUS_MASTER_KEY_KMS_ID`), a
  data key kept wrapped in the database so every node unwraps the same
  one; and a PLC rotation key that signs in KMS
  (`PDS_PLC_ROTATION_KEY_KMS_KEY_ID`, as the reference, or `keys set
  plc-rotation-key --kms-key-id`), never stored here. Key backups name
  KMS keys by id.
- `aurora-locus keys rewrap --to file --path <new> | env --out <file> |
  kms --kms-key-id <id>` (offline): re-encrypts every stored secret under
  a new master key in one transaction; nothing changes if it fails.
- Backups for SQLite installs: `aurora-locus backup create
  [--passphrase-file] [--wait]` (or scheduled with
  `backups.every_hours`, keeping `backups.keep`) writes a consistent
  database snapshot, every object it names, a key backup and, last, a
  manifest; the delete job holds off while one runs, so nothing the
  snapshot names is deleted before it's copied. `backup list`.
- `backup restore <dir> --backend disk|s3` (offline, only into an empty
  install, every refusal before anything is written): restores the
  database and objects, restarts pending blob moves, releases the old
  install's leases, sets the next event's seq above what relays report
  (`--seq-floor`, `sync.restore_seq_margin`), lists accounts whose live
  DID documents don't list their restored signing key, re-announces every
  account (`#identity`, `#account`) and, with `--emit-sync`, writes a
  fresh commit and `#sync` for each active one.
- `backup post-restore` for after a Postgres point-in-time recovery:
  checks every tracked object, brings deleted ones back from a versioned
  bucket's earlier versions (or, with `--backend`, from the restored
  backend), stops when most are missing, ends a running blob migration,
  and finishes as `backup restore` does.
- `aurora-locus migrate blobs --to disk|s3` moves every blob to another
  backend while the node keeps serving: copy passes, a verify, then a
  short pause (bounded by `blobs.cutover_max_pause_ms`) for a final pass
  and the flip; every node then reloads onto the new backend. Uploads in
  the pause get a retryable 503. `--status` follows it, `--cancel` ends it
  without cutting over, and objects missing from the source hold the
  cutover until `--accept-missing`. The old backend's objects are left
  for the operator.
- `aurora-locus migrate storage --to postgres --url <url>` (offline)
  copies a SQLite install into an empty Postgres database in one
  transaction, with every sequence continuing above what was copied; it
  refuses a node-generated master key file (declare it shared, or rewrap
  first) and a running blob migration.
- `aurora-locus migrate hostname <new>`: prepares a new hostname
  (reserved against handles; `/tls-check` approves it so a certificate can
  be issued; it serves only health), checks it reaches this install over
  HTTPS, and `--confirm` makes it the hostname on every node. A job then
  moves every did:plc account's PDS endpoint and every hosted did:web
  document, with `#identity` for each, and lists accounts it can't move.
  The old hostname keeps full service, and its service DID stays an
  accepted token audience, while any DID document names it; then it
  becomes a former hostname that serves its `did.json` forever and
  redirects everything else. `--cancel`, `--close` (after
  `identity.hostname_transition_days`) and `--status`. Refused outside
  the standalone role. OAuth: each served host has its own
  protected-resource metadata, and the issuer lists every served origin.
- `aurora-locus import reference-pds <data dir> --env <pds.env>`: turns a
  stopped reference PDS (0.5.x) into a locus install with the same
  hostname, DIDs, handles, repos, blobs, sessions and firehose position.
  Offline, into an empty SQLite install (`migrate storage` moves it to
  Postgres after), refused while the reference has its databases open.
  It brings over settings through the env mapping, the JWT and DPoP
  secrets, the PLC rotation key (as current) and the admin password;
  accounts, app passwords, refresh tokens, emailed tokens, invites, OAuth
  state and preferences; each repo's signing key and the blocks its
  current tree reaches (reference counts rebuilt by walking the tree;
  unreachable blocks dropped), the record index with takedowns, and blob
  metadata; and the event log within retention, with seqs continuing from
  the reference's last. Disk blobs stay in place under the blob dir's
  parent (copied when its name is one of locus's prefixes); quarantined
  ones are copied into `quarantine/`. Trusted proxies are set to the
  reference's ranges, and setup is marked complete.
- Imported scrypt passwords log in and become Argon2id on the first
  successful login; imported app passwords are found the reference's way
  until first used, then get a lookup hash and an Argon2id hash. Access
  tokens a reference PDS issued before the import (legacy, and OAuth ones
  signed with its JWT secret) are accepted until they expire.
- The shard role (`LOCUS_ROLE=shard`), to the reference PDS's entryway
  contract: the entryway's URL and DID are settings
  (`PDS_ENTRYWAY_URL`, `PDS_ENTRYWAY_DID`); its token verify key, PLC
  rotation key and admin token come from env on the first boot and change
  after that with `keys set entryway-verify-key` (the previous key stays
  accepted 2 hours unless `--revoke-previous`),
  `keys set entryway-plc-rotation-key` (earlier keys stay accepted until
  `--revoke-previous`) and `keys set entryway-admin-token`. A shard
  accepts the entryway's ES256K access tokens (legacy and OAuth, the
  OAuth ones checked statelessly, `ref:` scopes dereferenced through the
  entryway), passes account-management calls to the entryway with the
  client's credentials or re-signed as the account, serves no OAuth
  server, invites or `/.well-known/atproto-did`, redirects
  `/.well-known/change-password`, names the entryway as its
  authorization server, and creates accounts from a genesis operation the
  entryway's PLC rotation key signed (submitting it to PLC itself). It
  holds no PLC rotation key of its own and runs no PLC key scan.
- Locus shard callbacks, for a locus entryway: `.shard.setCallbackToken`
  (only a single-use service JWT from the entryway's token key; the shard
  keeps a hash of the token), and, with that token, `.shard.revokeSessions`
  (a session, or every token of an account issued before a time; checked
  on every request for 2 hours), `.shard.setVerifyKeys` and
  `.shard.setPrivateTierBlock` (the shard's own operator API then only
  shows the block). `describeCapabilities` gives the role.
- Shard restore: `backup restore` and `backup post-restore` on a shard
  require `--entryway-verify-key` and `--entryway-plc-rotation-key` (the
  entryway's current keys replace the restored ones) and refuse every
  hosted account's tokens issued before the restore.
- The entryway role (`LOCUS_ROLE=entryway`): accounts, logins, handles and
  the PLC rotation key for shards behind it. `shard add <url>
  --admin-password-file <f>` probes a shard (`describeCapabilities`),
  checks its admin password and, on a locus shard, installs a callback
  token; `shard list`, `shard weight`, `shard drain`. New accounts go to
  the shard with the most room for its weight: the entryway reserves a
  signing key there, signs the genesis operation with its PLC rotation
  key and has the shard create the account, keeping the email, password,
  invite and sessions. Its tokens are ES256K with its token key (`keys
  show` gives it, as did:key and hex), access tokens addressed to the
  account's shard with a `sid`. It takes the calls shards re-sign as the
  account, tells the shard of status, handle and deletion changes
  (`admin.updateSubjectStatus`, `admin.updateAccountHandle`,
  `admin.deleteAccount`), and forwards repo and other calls to the
  account's shard. `com.atproto.temp.dereferenceScope` is served (a locus
  entryway sends full scopes).
- Entryway pushes to locus shards, through a durable per-shard outbox
  (delivered in order, kept until the shard acknowledges; a later
  private-tier block for the same account, or a later key set, replaces
  a queued one): every session revocation (logout, password change or
  reset, app-password revoke, OAuth revoke, takedown) is queued in the
  same transaction as `revokeSessions`, private-tier blocks as
  `setPrivateTierBlock`, and re-adding a shard re-sends the keys and
  every account's block. OAuth tokens from an entryway are ES256K,
  addressed to the account's shard with the full scope and `sid` = the
  grant, so shards check them statelessly. `keys rotate-entryway-key`
  sends shards `{old, new}`, switches signing once every shard has it
  (`--confirm <shard>` for a non-locus one) and sends `{new}` two hours
  later. `keys set plc-rotation-key --confirm <shard>` records shards set
  to a pending PLC rotation key, which becomes current only once every
  shard taking accounts is confirmed (or with `--acknowledge-unconfirmed`);
  once one is, the pending key can't be replaced or discarded. The
  console's Shards page lists the shards, their queues and a rotation's
  progress.
- Offline commands (`import reference-pds`, `keys rewrap`, `backup
  restore`, `backup post-restore`, `migrate storage`) refuse to run while a
  node is running: on SQLite every node holds an exclusive lock on
  `<data>/node.lock` (so one node per data dir), on Postgres a shared
  advisory lock that an offline command needs exclusively.
- `jobs pause <name> [--resume]` and `jobs run <name>`: a paused job stops
  within seconds and isn't taken up again; a run restarts it now.
  `jobs list` shows both.
- The orphan sweep (daily): lists the blob store under locus's prefixes
  (and an import's in-place prefixes, never the rest of a disk root) and
  queues for deletion every key older than a day that no blob, branding
  asset, move or queued delete names.
- Repair tools (admin): `repo rebuild <did>` (the reference's
  `rebuild-repo`: a new tree and signed commit from the record index, the
  account's blocks re-counted so the old tree's go to GC, `#sync`;
  records whose blocks are gone are listed), `repair repo <did>` (the
  record index made to match the tree, with blob references and
  backlinks) and `repair identity <did>` (a did:plc document set back to
  the account's handle, this PDS and its signing key in one operation,
  then `#identity`).
- `sequencer recover [--did] [--since]` (the reference's
  `sequencer-recovery`): replays the retained event log onto repositories,
  adopting each account's newest logged commit whose tree is whole (blocks
  re-counted, record index rebuilt, `#sync`). Accounts it can't recover
  are recorded, and `repair repos --from-sequencer` replays their logged
  record changes into the index and rebuilds them. `keys rotate-account
  --recovery` rotates the accounts recovery touched.
- Redis for rate limits and replay windows: `LOCUS_REDIS_URL`, or the
  reference's `PDS_REDIS_SCRATCH_ADDRESS` (`host:port`) and
  `PDS_REDIS_SCRATCH_PASSWORD`. With it, rate-limit counters (backend
  `auto` or `redis`) and every replay window (DPoP proofs, client
  assertions, request objects, code challenges, entryway service tokens)
  are shared through Redis; without it they stay in the database. A node
  that can't reach its Redis doesn't start. Nodes warn at boot when
  another live node has a different role or Redis URL.
- Prometheus metrics at `/metrics`: XRPC requests and latency by NSID
  and status, commit and import-verify time, sequencer lag and events,
  firehose subscribers and drops, job runs, rate-limit refusals, blob
  bytes, database pool connections, kryphocron encodes, scanner calls and
  gated media fetches. Readable from `metrics.allowed_ips` (loopback by
  default) or with `metrics.token` (`LOCUS_METRICS_TOKEN`); off with
  `metrics.enabled`.
- A differential conformance harness (`scripts/conformance.sh`,
  `crates/locus-conformance`): the same XRPC scenarios and firehose
  against a fresh node and the reference PDS (`@atproto/pds` 0.5.51 in
  Docker) on a shared mock PLC, with values that legitimately differ
  normalized and deliberate differences listed with their reasons in
  `conformance/allowlist.json`.
- `com.atproto.server.reserveSigningKey`, in every role (rate-limited per
  IP; unused keys expire after a day).
- Direct TLS proves certificates by TLS-ALPN-01 on the HTTPS port when
  HTTP-01 fails, or alone with `LOCUS_TLS_HTTP_LISTEN=off`, so port 80 no
  longer has to reach the node.
- `--force` for `migrate storage` and `import reference-pds`: they run
  while a node holds the install, with a warning. `keys rewrap`,
  `backup restore` and `backup post-restore` refuse `--force`.
- Service-auth replay protection: a service token for a procedure (any
  `com.atproto.admin.*` procedure included) needs a `jti` and is good once,
  per issuer, until it would expire, in Redis or the database; queries and
  `uploadBlob` may reuse a token. Inbound service tokens live at most an
  hour (`exp - iat` up to an hour and a minute; without `iat`, `exp - now`
  up to an hour).
- Optional hCaptcha for web sign-up (the account portal and the OAuth
  sign-up page), as the reference: on with a site key
  (`accounts.hcaptcha_site_key`, `PDS_HCAPTCHA_SITE_KEY`) and a secret
  (`PDS_HCAPTCHA_SECRET_KEY` on first boot, then `aurora-locus keys set
  hcaptcha-secret`), checked against `accounts.hcaptcha_verify_url`.
  `createAccount` itself isn't gated.
- `PDS_SERVICE_DID`: an explicit service DID, recorded at setup (and by
  `import reference-pds`), used for `describeServer`, token audiences and
  inbound service auth. It can't change in 0.1: a different value later is
  ignored, logged and shown as a console warning. The host's `did.json` and
  membership assertions keep `did:web:<host>`.
- A hostname-migration wizard in the console (owners): prepare a
  candidate, its pre-checks and certificate state, confirm (freshly
  confirmed, typing the new name), the job's progress and stragglers,
  cancel, and close after the window, through the same admin methods as
  `aurora-locus migrate hostname`. The console warns while a migration is
  prepared or running and while accounts still point at an old host; the
  account portal tells such an account what to do.
- `viewer.hostname.status` reports each migration's progress and
  straggler count, and with `checks=false` a prepared candidate's last
  pre-check results instead of running them; the pre-checks include
  `/tls-check` approving the candidate.
- The console's status pages (Home, Services, Hostname, Storage, Jobs)
  refresh live over server-sent events (`/admin/live`): signed in like the
  console, bounded per sign-in and per node, with keepalives and a maximum
  lifetime. The pages still work without JavaScript; the one script is
  served from this site and only these pages' CSP allows it.
- Jobs "Run now", "Pause" and "Resume" buttons in the console (admins),
  through `admin.jobs.runNow` and `admin.jobs.setPaused`; the Storage page
  lists backups.
- The reference-import report in the console (counts and what was
  skipped), from the new `viewer.getReferenceImport`.
- `/` answers with the reference's plain banner, or with
  `server.landing_page` on a landing page in the published theme (custom
  CSS and uploaded fonts included, as on the portal), previewed in the
  branding editor; `/robots.txt` as the reference.

- A release workflow: pushing a `v*` tag builds the image (fully optimized),
  starts it and checks its health, then publishes it to
  `ghcr.io/<owner>/aurora-locus` as `X.Y.Z`, `X.Y` and `latest` (a prerelease
  gets only its own tag). It refuses a tag that differs from the workspace
  version.

### Changed

- A Helm chart (`deploy/helm/aurora-locus`): the small profile runs one pod
  on SQLite with a PersistentVolume, the large one any number of pods on
  Postgres and S3. Headless setup, an Ingress for the hostname and the
  handle wildcards, and refusals for values that can't work.
- `deploy/docker/compose.postgres.yaml`: Postgres on the same machine.
- Several nodes starting together with headless setup: the ones another
  node beat to it log that and serve, instead of an error saying they're
  still in setup mode.
- Caddy's address on the Docker network is `LOCUS_CADDY_IP` in `.env`; the
  installer no longer edits `compose.yaml`.
- Guides: running with Docker by hand (`docs/docker.md`) and on Kubernetes
  (`docs/kubernetes.md`).
- Signing moves to the k256/p256/p384/p521 0.14 crates (with proto-blue
  and kryphocron 0.4.7 on them too), off crypto-bigint 0.5 and its timing advisory
  (RUSTSEC-2026-0387): repo commits, PLC operations and OAuth tokens are
  signed with the fixed constant-time code.
- kryphocron 0.4.6, with ruzstd 0.9.1: a small pre-encoded post can no
  longer make the decoder allocate a large block before the size limit
  applies (RUSTSEC-2026-0344).
- HTTPS installs send `Strict-Transport-Security: max-age=31536000` (not
  including subdomains).
- OTLP trace export: with `OTEL_EXPORTER_OTLP_ENDPOINT` set, a serving node
  sends a span per request over OTLP/HTTP, plain HTTP to a local collector
  or agent (`OTEL_SERVICE_NAME`, default `aurora-locus`).
- `blobs.public_cache_max_age_s` (default 0: none, as the reference) lets
  public blobs carry `Cache-Control: public, max-age`; never gated or
  private-only ones.
- Blob responses stream for at most `blobs.stream_timeout_ms` (default 4
  min, within the delete grace), and `getRepo` CARs for at most
  `sync.get_repo_timeout_ms` (default 10 min); a cut-off stream ends with
  an error, not a short body.
- `accounts.tombstone_plc_on_delete` (default off, as the reference):
  deleting an account tombstones its did:plc, only while its document still
  names this PDS. The identity repair job no longer counts an account being
  deleted as live.
- Accounts export their audiences:
  `app.nearhorizon.locus.account.exportAudiences` and the portal's Export
  page (full sessions only).
- The KMS master-key message no longer says KMS isn't available.
- CI: format, lint and tests (with Postgres and Redis), and a dependency
  audit with the advisories that don't apply listed and explained.
- Suspending an account suspends it: `account suspend <did> --days <n>`
  (or `--until <time>`, with `--note`), the console's Suspend card and
  `moderator.account.suspend` set the `suspended` status until a time (at
  most ten years). No sign-in, writes or public reads (`RepoSuspended`)
  meanwhile; `#account` says `suspended`; a job lifts it when the time comes,
  or `account unsuspend` earlier. Only an active account can be suspended.
  The command deactivated the account before; the console's deactivation
  card is now called Deactivate.
- The rate-limit bypass key and the metrics token are secrets in the key
  store, no longer settings any operator could read: `keys set
  rate-limit-bypass-key` / `keys set metrics-token` (`--remove` removes
  them), `PDS_RATE_LIMIT_BYPASS_KEY` / `LOCUS_METRICS_TOKEN` on first boot.
  A value an earlier version kept as a setting moves into the key store on
  start, and the values its audit entries recorded are removed.
- Console sign-in limits (passwords and codes, per address and per
  operator) apply even with rate limits off or bypassed.
- The console and account portal no longer show a storage error's text:
  it goes to the log, and the page shows a generic message.
- The rate-limit bypass header is compared in constant time.
- A private reply whose thread root's threadgate can't be fetched is
  refused (a root with no threadgate still allows it); it was allowed. The
  threadgate's following rule for a root author on another PDS asks the
  block-source or public AppView, as the block check does, not the private
  AppView.
- The console's "Create an account" form offers did:plc or did:web, with
  did:web's trade-offs (DID tied to the hostname, no rotation keys, moving
  away needs the document served elsewhere) shown next to the choice.
- The console's invite list shows the uses left (it showed the total) and
  marks a code with none left "used up", without a Disable button.
- The Docker image build keeps cargo's downloads and build output in
  BuildKit caches and installs the pinned toolchain in its own layer, so a
  rebuild after a small change recompiles only the workspace; link-time
  optimization is off by default for builds on a server (build args turn
  it back on).
- The private tier has its own AppView setting, `appview.private_url` and
  `appview.private_did` (`LOCUS_PRIVATE_APPVIEW_URL`/`_DID`; in the setup
  wizard's private posts step and the console's services page), for a
  prism that doesn't serve public reads. It may name the same service as
  `appview.*`, but must be entered: with it empty the private tier is off.
  The block check for a remote parent author falls back to the public
  AppView, never prism, and fails closed with neither.
- `deploy/install.sh` asks for the handle domain, defaulting to the
  hostname as the reference's installer does; it used the parent domain,
  which for a PDS at `example.com` made the wildcard `*.com`, so no handle
  under the hostname was served.
- The console's sign-in code setup shows a QR code, and a code refused
  because the server's and the device's clocks disagree says by how much.
- `deploy/install.sh` checks its ports before building: it stops if 80 or
  443 is taken, and asks for another local port when 3000 is
  (`LOCUS_LOCAL_PORT` in the compose stack's `.env`).
- `http.internal_hosts` entries are reserved: they can't be taken as a
  handle or did:web host, and saving an entry that already is a handle,
  did:web or PDS hostname is refused.
- `include:` permission sets are fetched from the authority's PDS under
  the stricter URL rule (no IP-literal hosts, in every mode), as the
  reference.
- Nodes also report dev mode, SSRF protection and the master key source
  at boot; the console warns on every page while a live node runs with
  SSRF protection off or ignores `PDS_DEV_MODE`, and when live nodes
  disagree on a reported value.
- Record JSON is parsed as strictly as the reference: a `$type` that is
  null, not a string or empty, a `$type: "blob"` object that isn't a
  complete blob ref, and a `$link` or `$bytes` object with other fields
  are refused (found by the atproto interop fixtures).
- Handles with surrounding whitespace are a syntax error, as in the
  reference (they were trimmed and accepted).
- Datetime inputs (`deactivateAccount`'s `deleteAfter`, birth dates) with
  a non-digit in the fraction, an out-of-range field or a sign no longer
  panic or wrap; they're refused.
- Answers now match the reference PDS where the conformance run found
  them apart: a missing or malformed query parameter or JSON body is a 400
  `InvalidRequest` (not a plain-text error); handle syntax errors on
  handle inputs are `InvalidRequest` (disallowed TLDs and service-domain
  rules stay `InvalidHandle`); `createAccount` with a taken handle is
  `InvalidRequest` and always returns `didDoc`; `refreshSession` includes
  the email fields; `describeServer` has `blobUploadLimit` and `contact`
  and no `phoneVerificationRequired`; `listRepos` gives a cursor on every
  page with rows; `getBlocks` serves only blocks a tree references; a
  duplicate app-password name is `InvalidRequest`.
- More answers match the reference PDS: procedures with no input refuse a
  request body (`InvalidRequest`, after auth); sync reads check their DID,
  TID, NSID and record-key parameters and `getBlocks` requires `cids`; a
  firehose cursor that isn't an integer gets an `InvalidRequest` error
  frame instead of a refused upgrade; `createAccount` for a DID that
  already has an account is `AlreadyExists`; operator methods without
  output answer with an empty body; PAR keeps `unsupported_response_type`;
  a DPoP proof is checked before the access token it comes with.
- The differential conformance run covers sync and firehose cursors, a
  migration between the two servers, email flows (with a mail catcher in
  `MAIL=1` mode), OAuth metadata and PAR, pipethrough to a mock AppView,
  preferences, and operator methods and takedowns.
- `checkAccountStatus` reports `importedBlobs` and `expectedBlobs` (they
  were always 0).
- A deactivated account can upload blobs again, as the reference, so a
  migration's blobs can arrive before activation.
- proto-blue pinned at a fix for its lazily loaded MST: a repository
  emptied of every record kept the last record's tree layer, so records
  written afterwards got a non-canonical data root (one other
  implementations wouldn't reproduce). Found by new property tests that
  also verify every `#commit` event from its own blocks and `getRepo`
  since every earlier rev.
- A block-source AppView for private replies to authors on other PDSes
  (`kryphocron.block_appview_url`, `kryphocron.block_appview_did`): when
  set, `app.bsky` blocks are checked there (for example Bluesky's AppView,
  when prism doesn't answer `getRelationships`) instead of the configured
  AppView; any error there still fails closed.
- Plain `http://` URLs for operator-configured endpoints (PLC directory,
  AppView, moderation and report services, scanner, S3, entryway,
  crawlers) need to be allowed per endpoint (`http.allow_insecure_http`):
  typed into the console, the CLI (`settings set ... --allow-insecure-http`)
  or the setup wizard, an `http://` URL is refused without it. A value from
  env or a reference `pds.env` allows itself, with a log line, so existing
  installs boot unchanged. The console warns about every endpoint on plain
  HTTP; switching back to `https://` drops the flag.
- On Postgres, input text with a NUL byte (a query parameter, a body
  field) is refused with 400 `InvalidRequest`; it answered 500, since
  Postgres can't store it.
- `com.atproto.admin.deleteAccount` of an account that's already deleted
  announces the deletion again (`#account` deleted), as the reference
  does, so a relay that missed it hears it.
- `backup post-restore` reports a blob migration it ended whether it was
  copying or paused (it reported only a paused one).
- Single-label handle domains (`.test`) are accepted in setup.
- Setup no longer adds the default relay when `PDS_CRAWLERS` is set
  (even empty) or the hostname is local.
- A leased job stops when a renewal hasn't answered before its lease could
  run out, so a slow database can't leave two nodes running it at once.
- Blobs uploaded after an import whose records already use them, and blobs
  an import brings in, are now checked for being private-only.
- The blob delete job skips keys a branding upload still uses.
- With the media gate on, an import now gates private-only blobs as it
  goes: uploads of its blobs and the blobs it promotes follow the new tree,
  and each `reindex` batch gates a blob whose last public record it removed
  (both waited for the import's last phase, so such blobs were public
  meanwhile). A rollback gates them again from the old tree.
- `RepoWriteBlocked` answers carry `Retry-After: 5`.
- `migrate blobs` runs its full verify (every row up to the copy mark)
  once before the first cutover, so a gap below the copied mark is caught
  (each pass verified only its own range); a verify that finds a gap runs
  another copy pass before the cutover is tried.
- A node whose blob store predates a backend flip serves a blob or
  branding upload missing from the old backend by reading the new one
  once (it answered 503).
- `backup create` checks it still holds its lease before writing the
  manifest, so a backup whose lease lapsed mid-copy is marked failed even
  before the renewer notices.
- A second `backup create` on the node running one is refused; it used to
  take the running backup's lease over (same holder) and run alongside it.
- `migrate storage --to postgres` sets the key sequence above every mark
  a blob migration recorded too, and names the blob migration it refuses
  to run alongside.
- Grouped operator methods (`.viewer.*`, `.moderator.*`, `.admin.*`,
  `.owner.*`) are refused below the group's role before the handler runs
  and parses the body; handlers still check their own role.
- The PLC key listing guard counts every stored PLC rotation key as held,
  so a node that hasn't reloaded since a pending key was stored can't
  record a listing without it and then let that key be discarded or
  replaced while a document names it.
- In the entryway role the PLC key listing guard re-fetches every
  account's document, since an entryway doesn't see the ops its shards
  submit.
- `keys drop-plc-key` of a KMS-backed key says to disable that key in KMS.
- A shard stops accepting a previous entryway verify key when its 2 h
  overlap ends (it accepted it until the next restart or key change).
- `keys set entryway-plc-rotation-key` keeps every stored key since the
  last `--revoke-previous`, even when set again before the node reloaded
  (a quick second change dropped the key set before it).
- A Postgres node refuses a master key file not declared shared
  (`LOCUS_MASTER_KEY_SHARED_FILE`) even when the file exists; before, only
  a missing file was refused.
- Reserving a signing key checks the install's master key first, as every
  other secret write does.
- The PLC key listing guard also re-fetches documents whose listing was
  checked in the same millisecond the key was stored or demoted, which may
  have been just before it.
- An audience listing page that answers after the listing's deadline is
  ignored; before, it was still applied, and as a last page it could
  delete audiences.
- A refresh that discards an audience copy from another AppView also drops
  the account's permission rows from that AppView.
- `import reference-pds` keeps the reference's handle domain
  (`.<hostname>`, or `PDS_SERVICE_HANDLE_DOMAINS`); before, it took the
  setup wizard's parent-domain suggestion.
- `import reference-pds` says when the blobs stay outside the data dir,
  since new uploads go there too and the node must be able to write it,
  and that the console needs an operator (`operator add`).
- Every 500 is logged; a blob store failure on upload answers with the
  generic message instead of the storage error.

- proto-blue is pinned to `skydeval/proto-blue` `fix/lazy-mst-trim`
  (`3e966d6`), which adds the lazily loaded MST (with the emptied-tree fix).
- A store test now exercises the Postgres blob row lock, which the HTTP
  suite on Postgres skips along with the SQLite-seeded blob, audience and key
  tests; the CI and `check.sh` comments say where each path is covered.
- `scripts/check.sh` installs `proto-blue-codegen` when it's missing, and the
  architecture doc gives the install command.

### Security

- Inbound service tokens: the one-hour lifetime cap no longer trusts the
  signer's `iat`. A token with a far-off `exp` and an `iat` just before it
  passed the cap and left a replay record that long; now an `iat` more than
  a minute ahead is refused, which bounds `exp` as well. The shard
  callback-token endpoint uses the same check.
- The SSRF-safe HTTP clients ignore the `HTTP_PROXY`, `HTTPS_PROXY` and
  `ALL_PROXY` environment variables. A proxy resolves names itself and
  skipped the connect-time address check.
- Access tokens a reference PDS issued before an import are accepted only for
  the reference's access lifetime: they must have lived at most two hours
  (plus a minute of skew), and none is accepted once the import is older
  than that. Before, one with a long `exp` stayed valid until it expired,
  with no session to revoke. The same rule covers the OAuth (DPoP) path.
- `getMembershipAssertion` reads the bearer token like every other endpoint
  (the scheme is case-insensitive) and applies the one-hour service-token
  lifetime cap, so a long-lived signed token can no longer mint assertions.
