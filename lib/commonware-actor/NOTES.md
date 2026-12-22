# commonware-actor 2026.5.0 backport notes

This directory vendors the `commonware-actor` 2026.5.0 crate, with the
mailbox implementation adapted to the fork-pinned `commonware-runtime`
2026.3.0. The runtime itself was not upgraded. The package version remains
`2026.5.0` intentionally so the unchanged upstream consensus dependency
constraint resolves to this crate through the root patch.

## Dependency changes vs upstream 2026.5.0

- `commonware-runtime`: `2026.5.0` -> `2026.3.0`
- `commonware-macros`: `2026.5.0` -> `2026.3.0`
- dev-only `commonware-utils`: `2026.5.0` -> `2026.3.0`
- `prometheus-client = 0.24.0` was added as a direct dependency. This is the
  same version used by the fork's vendored `commonware-consensus` 2026.3.0 and
  by `commonware-runtime` 2026.3.0.
- Other dependency versions were left at the upstream 2026.5.0 requirements.

## Metrics adaptation

Upstream 2026.5.0 uses the newer runtime `MetricsExt` API:

```rust
backoff: metrics.counter("backoff", "number of enqueue calls that requested backoff")
```

The 2026.3.0 runtime has no `MetricsExt`. `src/mailbox.rs` therefore uses the
2026.3.0 idiom instead:

```rust
let backoff = Counter::default();
metrics.register(
    "backoff",
    "number of enqueue calls that requested backoff",
    backoff.clone(),
);
```

where `Counter` is `prometheus_client::metrics::counter::Counter`.

This preserves the metric name/help and shared-counter behavior, but not every
lifecycle detail of the 2026.5.0 `Registered<Counter>` handle:

- 2026.5.0 deduplicates an identical registration and returns another handle.
- 2026.3.0 panics on a duplicate registration for the same fully prefixed
  metric name plus attributes.
- 2026.5.0 can unregister when the last registered handle drops; 2026.3.0's
  register-only API does not expose equivalent per-metric unregistration.

Callers therefore must keep the established consensus pattern of giving each
mailbox a unique metrics label. That pattern already exists in the upstream
call sites (`resolver_mailbox`, `batcher_mailbox`, actor `mailbox`, etc.).

## `child` vs `with_label`

No child shim was added. The public constructor signatures are unchanged and
simply accept `impl Metrics`:

```rust
pub fn new<T: Policy>(metrics: impl Metrics, capacity: NonZeroUsize)
    -> (Sender<T>, Receiver<T>);

pub fn new_unreliable<T: UnreliablePolicy>(
    metrics: impl Metrics,
    capacity: NonZeroUsize,
) -> (UnreliableSender<T>, UnreliableReceiver<T>);
```

`context.child(...)` is a 2026.5.0 `Supervisor` API and does not exist on the
2026.3.0 runtime. When integrating the 2026.5.0 consensus ingress files,
translate mailbox construction sites mechanically from, for example:

```rust
mailbox::new(context.child("mailbox"), cfg.mailbox_size)
```

to:

```rust
mailbox::new(context.with_label("mailbox"), cfg.mailbox_size)
```

For these mailbox calls this is semantically sufficient because the mailbox
only needs a metrics context; it does not use the 2026.5.0 supervision tree.
The same `child` -> `with_label` API gap will also appear elsewhere in the
2026.5.0 consensus code, but those call sites are outside this crate and are
the integrator's responsibility.

The vendored consensus crate should depend on this package the same way
upstream 2026.5.0 consensus does:

```toml
[dependencies.commonware-actor]
version = "2026.5.0"
```

The root `[patch.crates-io]` entry then resolves that requirement to this
vendored directory. Until the consensus dependency is added, cargo may warn
that the patch is unused; that is expected in this transitional state.

## Public API preserved

The upstream public item names and constructor/type signatures are intact:

- crate root: `Feedback`, `Unreliable<T>`
- `mailbox::Overflow<T>`
- `mailbox::Policy`
- `mailbox::UnreliablePolicy`
- `mailbox::Sender<T>`
  - `Clone`, `Drop`, `Debug`
  - `enqueue(&self, message: T) -> Feedback`
- `mailbox::Receiver<T>`
  - `Drop`
  - `recv(&mut self) -> Option<T>` (async)
  - `try_recv(&mut self) -> Result<T, TryRecvError>`
- `mailbox::UnreliableSender<T>`
  - `Clone`, `Drop`, `Debug`
  - `enqueue(&self, message: T) -> Unreliable<Feedback>`
- `mailbox::UnreliableReceiver<T>`
  - `Drop`
  - `recv(&mut self) -> Option<T>` (async)
  - `try_recv(&mut self) -> Result<T, TryRecvError>`
- `mailbox::new`
- `mailbox::new_unreliable`

There are no intended public signature deviations from upstream 2026.5.0.

## Tests and benches

The upstream unit tests, loom tests, and criterion benchmark sources are
included. Their metrics mocks were rewritten for the 2026.3.0 `Metrics` trait,
and the two metrics tests use `with_label` instead of `child`.

## Workspace wiring

This crate follows the same vendored-crate pattern as `commonware-consensus`
and `commonware-storage`:

- listed in the root workspace `exclude` array;
- not a root workspace member;
- exposed to dependents through `[patch.crates-io]` as
  `commonware-actor = { path = "lib/commonware-actor" }`.

Because it is deliberately excluded from the root workspace, check it as a
standalone package, for example:

```sh
cargo check --manifest-path lib/commonware-actor/Cargo.toml -p commonware-actor
```

or from inside `lib/commonware-actor`:

```sh
cargo check -p commonware-actor
```

## Verification status

Compilation has **not** been verified yet in this checkout. The vendoring
agent's background session did not have permission to execute `cargo` or
`docker`, even for the prescribed Docker recipe. Treat compilation as pending
before integrating the consensus ingress changes. The intended container-side
check is:

```sh
apt-get update && apt-get install -y cmake &&
cc -c /work/docker/shim.c -o /tmp/shim.o &&
cd /work/lib/commonware-actor &&
CARGO_TARGET_DIR=/tmp/target \
RUSTFLAGS="-C link-arg=/tmp/shim.o -C target-cpu=x86-64-v2" \
cargo check -p commonware-actor
```

Use image `rust:1.97-bookworm`, mount the worktree at `/work`, and use cache
volumes `jc-cargo-registry:/usr/local/cargo/registry` and
`jc-target-bp:/tmp/target`.
