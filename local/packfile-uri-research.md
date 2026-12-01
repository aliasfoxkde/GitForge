# Packfile-URI Protocol Research

## 1. Wire Protocol Format

### 1.1 Protocol Scope

`packfile-uri` is **only available in Git Protocol Version 2**. GitForge's current smart HTTP implementation uses **protocol v1** (stateless RPC via `git-upload-pack`/`git-receive-pack` child processes).

### 1.2 V2 Protocol Wire Format

#### Server Capability Advertisement

The server advertises the capability `packfile-uris` in its capability-list section. Format: bare capability token `packfile-uris`. Clients MUST ignore unknown capabilities, so advertising is backward-compatible. Clients also need `side-band-all` or `side-band-64k` capability because `packfile-uris` in v2 requires it.

#### Client Request Argument

Client sends `packfile-uris <comma-separated-list-of-protocols>` as a pkt-line inside the `fetch` command. Currently only "http" and "https" are supported. Example: `packfile-uris http,https`.

#### Server Response

Response sections are separated by delimiter packets (0001). `packfile-uris` section comes AFTER `wanted-refs` and BEFORE `packfile`.

```
[acknowledgments flush-pkt]
[acknowledgments delim-pkt]
[shallow-info delim-pkt]
[wanted-refs delim-pkt]
packfile-uris delim-pkt
packfile flush-pkt
```

Each `packfile-uri` entry is a pkt-line: `"\1<40-hex-hash> <uri>\n"` (sideband 1).
- The hash is the pack contents hash (SHA-1 hex, as output by `git index-pack`)
- The URI is any string (currently only http/https are expected)

The `packfile` section (standard) follows:
- Section header: pkt-line `"\1packfile\n"`
- Actual packfile data multiplexed with side-band bytes (1=data, 2=progress, 3=error)

#### Client Behavior After Receiving

1. Download pack(s) from the `packfile` section (standard).
2. Download and index each pack from `packfile-uris` section URIs.
3. Perform connectivity check (fsck).
4. If fsck passes, update refs and write "keep" files.

### 1.3 V1 Protocol (Current GitForge)

GitForge currently serves **protocol v1 smart HTTP**. In v1:
- Packfile-URI support does NOT exist as a v1 capability.
- The entire pack is embedded in the HTTP response body.
- There is NO mechanism for the server to tell the client to fetch pack data from a URI.
- Even if `packfile-uri` were added as a capability string in the ref advertisement, there is no wire format in v1 for conveying URIs.

## 2. Server Requirements

### 2.1 What the Server Needs to Implement (V2)

1. **Capability Advertisement**: Add `packfile-uris` to the v2 capability-list.
2. **Protocol V2 Implementation**: GitForge currently only implements v1 smart HTTP. V2 support requires:
   - HTTP header negotiation: client sends `Git-Protocol: version=2` header
   - Server responds with `version 2\n` followed by capability-list
   - Capability-list format uses pkt-lines for the list of capabilities
3. **Fetch Command Handling**: Parse the v2 `fetch` command which has a different wire format than v1's want/have protocol:
   - Client sends: `fetch` command, then capability-list, then `wanted-refs`, then `packfile-uris`, then `have` lines, then `done`
   - Server responds with acknowledgments (ACK/NAK), optional shallow-info, wanted-refs, packfile-uris, packfile
4. **Packfile-URI Generation**: For each pack that will be sent, generate a URI entry. The simplest approach is to return URIs pointing to a `/packs/<hash>` endpoint on GitForge itself.
5. **Pack Serving Endpoint**: Serve pack data from a URL (e.g., the server's own pack storage).
6. **side-band-all Capability**: Required alongside `packfile-uris` in v2.

### 2.2 Minimal MVP Implementation Path

The Git documentation says a server can be trivially made compatible by:
1. Advertising `packfile-uris` capability
2. Tolerating the client sending `packfile-uris`
3. Never sending any `packfile-uris` section

This means: **advertising the capability without actually sending URIs is a valid implementation.** Old clients that don't request `packfile-uris` get the standard v2 pack. New clients that do request it also get the standard v2 pack (the section is just empty/absent). The "real" URI delivery can be added later.

This is the "compatibility shim" path mentioned in Git's own packfile-uri.txt: "The server can be trivially made compatible with the proposed protocol by having it advertise `packfile-uris`, tolerating the client sending `packfile-uris`, and never sending any `packfile-uris` section."

### 2.3 Full Implementation Path (for later)

When GitForge has a pack store (P0), it can:
1. Advertise `packfile-uris` and `side-band-all`
2. On fetch, for each pack that exists in the store, include a URI like:
   `packfile-uri = <sha1>\t<pack-hash>\thttps://gitforge.example.com/packs/<index-pack-hash>`
3. Serve packs at `/packs/<index-pack-hash>` from CAS or storage
4. The pack in the `packfile` section would be empty (just the header)

## 3. Existing GitForge Code Analysis

### 3.1 Direct References to packfile-uri

Only one reference exists in the codebase:

**`crates/gitforge-core/src/pack_cache.rs` line 86-97:**
```rust
/// Cache a pack file directly from bytes (e.g., received via packfile-uri).
pub async fn cache_pack(&self, data: &[u8]) -> Result<String>
```
This is a **preparation** for receiving pack data via external URIs, but the protocol to receive those URIs is not yet implemented.

### 3.2 Relevant Existing Code

#### `crates/gitforge-core/src/git_protocol/http.rs` (HttpGitHandler)
- **Current role**: Main HTTP Git protocol handler
- **Serves**: protocol v1 smart HTTP only
- **Key method**: `build_ref_advertisement()` — currently advertises:
  - `multi_ack_detailed no-done side-band-64k ofs-delta shallow deepen-relative` (upload-pack)
  - `report-status-v2 report-status delete-refs side-band-64k quiet atomic ofs-delta` (receive-pack)
- **No packfile-uri support**: `packfile-uri` is NOT in any capability string
- **No protocol v2 support**: No version negotiation, no v2 capability-list format

#### `crates/gitforge-core/src/git_protocol/mod.rs`
- Defines `GitProtocolHandler` trait with `upload_pack()` and `receive_pack()`
- Uses `FnHandler` wrapper
- **No packfile-specific method** — protocol is abstracted away

#### `services/git-server/src/main.rs`
- Routes: `/{owner}/{repo}/info/refs` and `/{owner}/{repo}/git-upload-pack`
- Uses `HttpGitHandler` for protocol handling
- No v2 negotiation (no `Git-Protocol: version=2` header handling)
- No packfile-serving endpoint for external URIs

#### `crates/gitforge-core/src/pack_cache.rs`
- `cache_new_packs()` — scans repo `.git/objects/pack/` for new packs, stores in CAS
- `find_matching_packs()` — **exists but returns empty** (precise pack-content matching deferred to P2)
- `cache_pack()` — stores raw pack bytes in CAS, returns hash
- **This is the infrastructure that would serve pack URIs** — packs are already stored in CAS

#### `crates/gitforge-core/src/storage.rs`
- `StorageBackend` trait — filesystem-based repo access
- No pack-serving capability

### 3.3 Existing Infrastructure That Helps

1. **PackCache in CAS** (`gitforge-cas`): Already stores packed objects. The infrastructure to serve pack bytes from a URI already partially exists.
2. **receive-pack pack caching**: After pushes, packs are already cached in CAS via `cache_new_packs()`.
3. **`cache_pack()` method**: Already accepts raw pack bytes — would be the sink for pack data served from URIs.
4. **No index-pack hash tracking**: The CAS stores packs but doesn't currently track the pack's index-pack hash (needed for URIs). This is a gap.

## 4. Which GitForge Crate Handles This

### Primary: `gitforge-core` (specifically `git_protocol::http`)

- `HttpGitHandler::build_ref_advertisement()` — add `packfile-uris` capability
- `HttpGitHandler::upload_pack()` — needs v2 support for protocol negotiation
- `GitProtocolHandler` trait — consider adding a new method for packfile serving

### Secondary: `git-server` (`services/git-server/src/main.rs`)

- Route handling for `/info/refs?service=git-upload-pack` with v2 negotiation
- New route for `/packs/{hash}` if serving packs externally
- V2 capability-list response format

### Supporting: `gitforge-cas` and `gitforge-storage`

- Need to expose pack index-pack hash for URI generation
- Need pack serving endpoint (HTTP handler)

## 5. Existing Git Implementations

### Git (C) — Reference Implementation
- `upload-pack.c`: Adverts `packfile-uris`, includes `allow_packfile_uris` field in `upload_pack_data`
- `fetch-pack.c`: Sends `packfile-uris http,https` request, parses `packfile-uris` section, downloads via `http-fetch`
- Uses `index-pack` hash for identifying which pack each URI corresponds to
- The actual pack in the `packfile` section is replaced with the URIs when URIs are present

### go-git-git2 (Rust)
- No known packfile-uri support currently

### libgit2 (C)
- No known packfile-uri support currently

### OpenAI Pando
- Production implementation of packfile-uri with CDN delivery
- Uses pack URIs for parallel concurrent downloads
- Regional caching via Express service

## 6. Critical Design Decisions

### 6.1 Protocol Version Decision

**The most significant finding**: `packfile-uri` only works with Git Protocol V2. GitForge uses V1. Two options:

**Option A: Implement V2 first**
- Full v2 smart HTTP support (negotiation, capability-list, fetch command)
- Then add `packfile-uris` capability
- Major undertaking: v2 has completely different wire format from v1
- Would replace the entire `git-upload-pack` child-based flow

**Option B: Shim only (backward-compatible)**
- Currently, advertising `packfile-uris` in v1 ref advertisement does nothing harmful
- Old v1 clients ignore unknown capabilities
- No wire format change needed for v1 — just advertise and don't act on it
- When v2 is eventually implemented, the capability is already advertised

**Recommended: Option B first, then A**
- For P2: just advertise `packfile-uri` in the v1 capability string (no functional change for v1 clients)
- For P1: implement full v2 protocol support, then `packfile-uri` becomes real

### 6.2 V1 Capability String Modification

Current `build_ref_advertisement()` capability string for upload-pack:
```
multi_ack_detailed no-done side-band-64k ofs-delta shallow deepen-relative agent=gitforge/0.1.0
```

To advertise `packfile-uri`:
```
multi_ack_detailed no-done side-band-64k ofs-delta shallow deepen-relative packfile-uri agent=gitforge/0.1.0
```

This is a **one-line change** to `crates/gitforge-core/src/git_protocol/http.rs:249`. It has no functional impact on v1 clients (the capability string is informational only in v1 — no wire format for the actual URIs exists in v1).

### 6.3 V2 Implementation Outline

If implementing full V2:

```
# Server responds to GET /info/refs?service=git-upload-pack with Git-Protocol: version=2 header:

# Client sends:
GET /info/refs?service=git-upload-pack HTTP/1.1
Git-Protocol: version=2

# Server responds:
000fversion 2\n
002eagent=git/2.56.0 packfile-uris side-band-all ...
0000

# Client sends fetch command:
000afetch
0045multi_ack_detailed side-band-64k ofs-delta shallow packfile-uris http,https
004f0000000000000000000000000000000000000000 refs/heads/main
000fpackfile-uris http,https
0025have <commit1>
0025have <commit2>
0009done

# Server responds:
0000acknowledgments flush-pkt
0000ACK <common-commit>
0000ready
0001shallow-info delim-pkt
0001wanted-refs delim-pkt
0040<hash> refs/heads/main
0001packfile-uris delim-pkt
0055packfile-uris section pkt-line
0055<sha1> https://gitforge.example.com/packs/<pack-hash>
0001packfile flush-pkt
0000packfile section data...
0000
```

### 6.4 Pack Serving Endpoint Design

For `/packs/{pack_hash}` endpoint:

```rust
// In services/git-server/src/main.rs:
async fn get_pack(
    Path(pack_hash): Path<String>,
    State(state): State<AppState>,
) -> Response {
    // 1. Look up pack in CAS by hash
    // 2. Return pack bytes with appropriate Content-Type
    // 3. Cache-Control: no-cache (packs are immutable but should not be cached indefinitely)
    // 4. ETag: pack hash for conditional requests
}
```

The pack hash should be the **index-pack hash** (the hash returned by `git index-pack` after the `pack\t` prefix), NOT just the CAS object hash. This is how clients identify which pack a URI corresponds to.

### 6.5 Index-Pack Hash Tracking Gap

Current pack caching stores packs in CAS but does NOT track the index-pack hash. The `cache_new_packs()` function in `pack_cache.rs` stores packs but the function to find matching packs (`find_matching_packs`) returns empty (deferred to P2).

To support packfile-URIs, need to:
1. Run `git index-pack` when caching a pack
2. Store the mapping: `index-pack hash -> pack bytes in CAS`
3. Query by index-pack hash when generating URIs

