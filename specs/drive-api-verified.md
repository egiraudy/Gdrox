# Google Drive API v3 — Phase 0 Verified Behavior

- Verified at: `2026-12-02T03:24:10.547020+00:00`
- Account: `egiraudy@gmail.com` (permissionId: `02008704329284817013`)
- Storage quota: usage=`127023665710` / limit=`5501853106176`

## 1. Idempotent Create (`files.generateIds` + Retry)

- **Result:** PASS — Duplicate create with pre-generated ID `1jv_246z9I44QUEY0y90yb18nTlRvaxYs` returned `409 Conflict` (`A file already exists with the provided ID.`).

## 2. `changes.list` on Folder Move

- Moved folder emitted change: `false`
- Child A emitted change: `false`
- Child B emitted change: `false`
- Total change entries observed: `0`

## 3. `changes.list` on Folder Trash

- Trashed folder emitted change: `false`
- Child A emitted change: `false`
- Child B emitted change: `false`
- Total change entries observed: `0`

## 4. Revisions, Checksums & HTTP `Range` Downloads

- v1: `headRevisionId=Some("0B8LSw-wPXPGJaytyOHNDek5rMndCeERsTTdaK3djTUdTNi8wPQ")`, `version=Some("1")`, `sha256Checksum=Some("4348e3b98e8a327b34ced39c1da9e67cdb4cd5e48e4d7960607a3ae403d35f0c")`, `md5Checksum=Some("e7b11e9c017496ec667c7bf8909d0e2d")`
- v2: `headRevisionId=Some("0B8LSw-wPXPGJTWxXYUdIdG5QV2Z1M1hhMng0L0tZMXBMeGE0PQ")`, `version=Some("2")`, `sha256Checksum=Some("90b834666bd99804aad5f0d312a8862f91872e635fd6063d42fe787c4e1d84ee")`, `md5Checksum=Some("ade6ef90c46be8672c373103b8f117cd")`
- `sha256Checksum` matches local SHA-256: `true`
- `revisions.list` count: `2` (ids: `["0B8LSw-wPXPGJaytyOHNDek5rMndCeERsTTdaK3djTUdTNi8wPQ", "0B8LSw-wPXPGJTWxXYUdIdG5QV2Z1M1hhMng0L0tZMXBMeGE0PQ"]`)
- `revisions.get?alt=media` Range: part1=`HTTP 206` (4096 B), part2=`HTTP 206` (12288 B), exact_match=`true`
- `files.get?alt=media` Range: part1=`HTTP 206` (4096 B), part2=`HTTP 206` (12288 B), exact_match=`true`

## Cleanup

- Sandbox folder `gdrox-phase0-spike-20261202-032410Z` (`1jv_246z9I44QUEY0y90yb18nTlRvaxYs`) moved to Drive Trash (`trashed=true`).
