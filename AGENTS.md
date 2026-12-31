# Wallet CLI agent guidance

Read [README.md](README.md), especially [branch status and client dependency](README.md#branch-status-and-client-dependency), before work. Recheck the current refs and PR status.

## Branch and dependency selection

- Use wallet `dev` for current development. Wallet [#6](https://github.com/asi-alliance/asi-chain-wallet-cli/pull/6) introduced the typed client integration. Reserve the default branch `main` for release promotions from `dev`.
- The merged `fix/asi-client-029-node-046` branch is review/image provenance, not the current development base. The separate `feature/cost-accounted-f1r3node` / #4 requires its own node/client compatibility review and is outside this regular-node integration.
- The Cargo Git dependency pins [F1R3FLY-io/rust-client `v0.3.3`](https://github.com/F1R3FLY-io/rust-client/releases/tag/v0.3.3) at `9bf296a5b57a6f6e1fc0eec1782ccb8b200e5964`, with node protocol crates at `21c50a9dd3d513a8db2e834e8fc41d026a03787f`. Its tree matched the `rust-client` `dev` merge `0c90f0b` when selected. This release checks the deploy window before signing and drops the Rholang dependency. It retains shard discovery from #107. Specifically, it discovers the signing shard from gRPC `DeployServiceV1.Status`, shares it across cloned clients, compares an explicit pin exactly, reports a pruned deploy state with an archive-node hint, reads the validator deploy Phlo parameters and rejects a signing price below the validator minimum. It also includes #105, #103 queue causes and #86 refusal reconciliation. Preserve the ASI metadata/vault ABI and carry positive uint256 Phlo prices into signing as `BigUint`. Keep the exact `rev` in `Cargo.toml` and the matching Git source in `Cargo.lock`; moving to another client revision needs a new compatibility review.
- Preserve ASI native-token metadata, exact raw-dust amounts and current system-vault ABI. Runtime client/node changes need a new exact pin and acceptance evidence; do not replay historical REV URI strings or old API structs blindly.

## Work and validation

Check `git status --short --branch` before edits. Read `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, `.github/workflows/compatibility.yml` and the selected source revision. Preserve unrelated local changes. If a checkout differs from the expected branch, compare files with the published revision before any alignment. Follow applicable workspace/owner Git permissions; this file grants no staging, commit, push, branch-change or merge permission.

Use the pinned toolchain, at most two build jobs (`CARGO_BUILD_JOBS=2`), and existing checks appropriate to runtime changes:

```bash
cargo fmt --check
cargo clippy --all-targets --features integration --locked -- -D warnings
cargo test --release --locked
cargo build --release --locked
cargo test --release --features integration --test node_compatibility --locked -- --nocapture
```

The owner authorized a new integration image from upstream `F1R3FLY-io/f1r3node-rust` dev at `49ce9074bc5aafef24ab5c25bfdd60685d64d464` on 2026-11-11. The workflow and topology must pin the same published digest. The former image at `e6e82cdc5c9bc794367e15314d9c22256a8ebc0b2457d9492d633b2453c4c1df` uses the old monetary protobuf and rejects this client's signatures. Keep the node CI job enabled and report failures honestly. Further source/image changes require a new compatibility review.

The integration command starts fresh isolated node state through the owned shard harness; inspect its ownership checks and do not stop an existing network or reuse real keys. Use the exact selected node-image digest in the workflow/topology. The owner authorized this dev image rebuild for the CI correction. The active source is `F1R3FLY-io/f1r3node-rust`; deprecated combined-parent and Scala sources are excluded.

For documentation-only changes, check links, branch roles, source revisions and whitespace; do not rebuild the node or application just for prose. Keep all published image labels/tags/digests true to their source.

For testnet ECR builds, use remote dev unless the owner explicitly selects another branch/revision/tag/release. Resolve its full SHA and build from clean verified inputs. Keep the committed client revision unchanged unless a separate compatibility update is authorized. Source compatibility does not authorize image publication or deployment.

## Command and security contracts

- Transfer amounts are raw dust and exact integers. Success requires canonical finalization plus a positive vault verdict. Unknown outcomes must retain the original deploy ID and must not cause an automatic second payment.
- Use explicit validator/observer URLs. Legacy observer settings require `OBSERVER_HTTP_PORT`; the old observer gRPC port is not a replacement. History/export require actual Hasura schema/permission/WebSocket acceptance under issue #5.
- Never commit private keys, real environment files, credentials, TLS private material or wallet exports. Keep funding/signing access separate from build and packaging checks. Do not use live-network transactions as a routine test.
