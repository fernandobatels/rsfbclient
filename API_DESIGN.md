# API design

This document describes how the public API of rsfbclient is shaped and the
patterns new code is expected to follow. Reviewers refer to it, and it grows
as new patterns come up in reviews.

## Goal: an organized client, not a 1:1 mapping of fbclient

rsfbclient is not a thin wrapper that mirrors the fbclient C API
(`isc_*` calls, raw handles, status vectors, DPB/SPB/BLR buffers). Those
details are the job of the lower layers. The public API should turn them into
a structure that is natural to use from Rust:

* **Concepts, not calls.** Expose what the user works with (connections,
  transactions, statements, cursors, blobs, events, services) as types with
  methods, instead of one function per fbclient entry point.
* **Owned values with clear lifetimes.** Resources acquired from the server
  are values the caller holds. Releasing them happens through explicit
  methods (`close`, `commit`, `rollback`) or `Drop`, never by remembering to
  call a matching free function.
* **Rust types in, Rust types out.** Parameters and results use Rust types
  (`Row`, `SqlType`, chrono or jiff values, `String`, `Vec<u8>`), not wire buffers or
  descriptor structs. Encoding, charsets and BLR are handled internally.
* **Errors as `Result`.** Failures come back as `FbError`, with the server
  diagnostics preserved, instead of status vectors the caller must inspect.
* **Same API for every backend.** The native client (linked or dynamically
  loaded) and the pure Rust client must expose the same behavior. A feature
  that only one backend can support must say so explicitly instead of
  silently behaving differently.

Being organized does not mean hiding Firebird. Firebird-specific features
(isolation levels, events, services, arrays, cancellation) are welcome, as
long as they are exposed through the same structured model.

## Layers

* `rsfbclient-core`: the traits (`FirebirdClient`, `FirebirdClientDbOps`,
  `FirebirdClientSqlOps`, ...) and the shared types. This is the low-level
  contract each backend implements.
* `rsfbclient-native` and `rsfbclient-rust`: the backends. They talk to
  fbclient or the wire protocol and may stay close to Firebird's own model.
* `rsfbclient`: the public, high-level API built on top of the core traits.
  The rules in this document apply mainly here.

When adding a feature, implement the low-level operation in the backends and
design the user-facing shape in `rsfbclient`, instead of exposing the
low-level operation directly.

## Patterns

### Return handles, don't keep hidden state

Stateful resources (cursors, statements, transactions, subscriptions) must be
returned to the caller as an owned value, and later operations are methods on
that value. Don't store a single "current" resource inside the connection that
other methods implicitly act on.

```rust
// Avoid: the connection keeps a global paged cursor
conn.open_paged_query(sql, params)?;
let rows = conn.fetch_page(100)?;
conn.close_paged_query()?;

// Prefer: the cursor is a value owned by the caller
let mut page = conn.query_paged(sql, params)?;
let (rows, has_more) = page.fetch(100)?;
page.close()?;
```

This allows more than one resource at a time, makes lifetimes explicit, and
lets `Drop` release what was acquired.

### Safe defaults on `Drop`

Every owned resource cleans up after itself, choosing the safe outcome:

* `Transaction` rolls back when dropped. Committing is always explicit.
* `Statement`, cursors and `PagedQuery` close their server-side statement.
* `Connection` detaches.

`Drop` cannot report errors, so it ignores them. Explicit methods (`commit`,
`rollback`, `close`) return `Result` for callers that need to know the
outcome. A resource left in an uncertain state (for example a cursor that
failed to close) is discarded, never reused.

### Invalid configurations should not compile

Builders use type parameters to track what was configured.
`NativeConnectionBuilder<Linkage, ConnType>` only offers `connect()` after a
linkage (`with_dyn_link`/`with_dyn_load`) and a connection type
(`with_remote`/`with_embedded`) were chosen, and only offers the methods that
make sense for that combination (`host` only for remote). Prefer this over
runtime checks when a configuration step is mandatory.

### One query API for every entry point

`Queryable` and `Execute` are implemented by `Connection`, `Transaction`,
`SimpleConnection` and `SimpleTransaction`. A new way of running SQL belongs in
these traits (or is offered on all of these types), so users get the same
behavior whether they use the default transaction or an explicit one.

### Typed parameters and rows

Parameters go through `IntoParams` (`()`, tuples, or a struct with
`#[derive(IntoParams)]` for named parameters) and results through `FromRow`
(tuples, or `Row` for dynamic access). New query methods should accept these
traits instead of raw `SqlType` vectors or column buffers.

### Generic and simple connections

`Connection<C>` is generic over the backend for callers who want static
dispatch. `SimpleConnection` hides the backend type behind one concrete type.
New features must be reachable from both.

### Options structs with tool-compatible defaults

Operations with many knobs (backup, restore, transaction configuration) take
an options struct or builder implementing `Default`, instead of long argument
lists. Defaults match the equivalent Firebird tool (`gbak`, `isql`) and choose
the safe behavior (for example, restore does not replace an existing
database unless asked). Each option documents what it maps to and which
Firebird version it requires.

### Cross-thread controls are separate handles

Operations that must happen while another thread is using the connection,
such as cancellation, are exposed as a small `Send + Clone` handle
(`StatementCancelHandle`) instead of requiring `&mut Connection`. The handle
only controls the attachment it came from and is revoked when that work ends.

### Version-dependent features fail clearly

Features that require a newer Firebird (protocol or server version) must
document the minimum version and return a clear `FbError` on older servers,
instead of silently ignoring the request.
