---
id: INV-0002
title: "The manager's stack: axum, utoipa and a Unix socket"
status: Concluded
author: Donald Gifford
created: 2026-12-29
---

<!-- markdownlint-disable-file MD025 MD041 -->

# INV-0002: The manager's stack: axum, utoipa and a Unix socket

<!--toc:start-->
<!-- markdownlint-capture -->
<!-- markdownlint-disable MD013 -->
- [Question](#question)
- [Hypothesis](#hypothesis)
- [Context](#context)
- [Approach](#approach)
- [Environment](#environment)
- [Findings](#findings)
- [Conclusion](#conclusion)
- [Recommendation](#recommendation)
- [References](#references)
<!-- markdownlint-restore -->
<!--toc:end-->

<!--docz:question:start-->
## Question

Does the stack DESIGN-0007 chose for the manager work as the design
assumes? In particular:

1. Can one `axum` router be served on a Unix socket and a TCP port at
   the same time?
2. Can a handler know the uid of whoever is on the Unix socket?
3. Can an OpenAPI document be generated from the VM definition types as
   they are today, and is it the same on every run?
4. Can a Rust client call it over the Unix socket, and follow a response
   that is streamed?
5. Is the document good enough for stock generators to make Go and
   TypeScript clients that work?
6. What does it cost in dependencies, build time and binary size, and
   does it pass the licence check and build on the minimum Rust version?

<!--docz:question:end-->

<!--docz:hypothesis:start-->
## Hypothesis

Yes to 1, 2 and 4: `axum` is built on `hyper` and Tokio, which have Unix
sockets. Unsure of 3: `ConsoleConfig` is a string or an object,
`VmConfig` refuses unknown fields, and two types are written as text
through `try_from`. Expected 6 to be expensive: IMPL-0007 guessed the
manager would have several times the VMM's dependencies.

<!--docz:hypothesis:end-->

<!--docz:context:start-->
## Context

DESIGN-0007 settled on HTTP and JSON with the schema in the Rust types
(its question 18), after setting ConnectRPC aside. Nobody had run that
stack here. IMPL-0007 makes this its Phase 0, and starts nothing else
until it is answered, because a "no" to question 3 would change either
the definition file's format or the plan.

**Triggered by:** IMPL-0007 Phase 0 (`docs/impl/0007-naos-manager.md`),
for DESIGN-0007 (`docs/design/0007-naos-manager.md`)

<!--docz:context:end-->

<!--docz:approach:start-->
## Approach

A small program was written outside the workspace and is kept on the
branch `spike/impl-0007-stack`, which is not to be merged (`spike/`,
about 370 lines).

1. Copy the definition types from `crates/naos-linux` as they are on
   `main`, with every `serde` attribute, and derive `utoipa::ToSchema` on
   them.
2. Serve six routes from one `axum::Router` on a Unix socket and on
   `127.0.0.1:18471` at once: a list, a get with a `404`, a create that
   takes a `VmConfig`, a route that says who is calling, a stream of
   server-sent events, and a body that grows by a line every 250 ms.
3. Call them with `curl --unix-socket`, with `curl` over TCP, and with a
   Rust client made of `hyper` and a `UnixStream`.
4. Print the OpenAPI document twice and compare.
5. Generate a Go client with `oapi-codegen` and a TypeScript client with
   `openapi-typescript`, and call the list and the `404` with each.
6. Count the crates, time a build with nothing cached, measure the
   binaries, run `cargo deny check` with the repository's `deny.toml`,
   and build with Rust 1.92.

<!--docz:approach:end-->

<!--docz:environment:start-->
## Environment

| Component | Version / Value |
| --------- | --------------- |
| Host | Linux 6.18, x86_64, 16 threads |
| Rust | 1.100.1, and 1.92.0 for the minimum-version check |
| `axum` | 0.8.9 |
| `utoipa` | 6.0.0 (`utoipa-gen` 6.0.1), with `preserve_order` |
| `tokio` | 1.55.1 |
| `hyper`, `hyper-util` | 1.13.1, 0.1.23 |
| `oapi-codegen` | 1.16.3 (what `@latest` of its v2 command resolved to), Go 1.26 |
| `openapi-typescript`, `openapi-fetch` | 7.13.0, with TypeScript 5 and Node 24 |
| Date | 2026-12-29 |

<!--docz:environment:end-->

<!--docz:findings:start-->
## Findings

### 1. One router, two listeners

Works with no code of our own between `axum` and the sockets.
`axum::serve` takes a `tokio::net::UnixListener` as readily as a
`TcpListener`, and the same `Router`, cloned, is given to both. A VM
created over the socket was listed over the port.

### 2. Who is calling

Works. `axum`'s `Connected` trait is implemented for the Unix listener's
stream, where `peer_cred()` gives the uid and the pid, and a handler
takes it as `ConnectInfo`:

```text
$ curl --unix-socket spike.sock http://localhost/v1/whoami
Unix { uid: 1000, pid: Some(2097788) }
$ curl http://127.0.0.1:18471/v1/whoami
Tcp(127.0.0.1:43712)
```

One type serves both listeners, so a handler can tell a local caller
from a remote one. That is what the later TCP listener needs in order to
ask one for a token and not the other.

### 3. The OpenAPI document from the existing types

Works, **with attributes added and no type changed**. The definition
file's format is untouched.

What `utoipa` 6 could not derive by itself, and what each needed:

| Type | Problem | What it took |
| --- | --- | --- |
| `PathBuf` (four fields) | No schema for it | `#[schema(value_type = String)]` on each field |
| `Ipv4Addr` (`gateway`) | No schema for it | `#[schema(value_type = String, format = "ipv4")]` |
| `Cidr`, `Mac` | Written as text through `serde(try_from = "String")`, which the derive does not follow, and `value_type` is not accepted on a struct with named fields | No derive on the type. `#[schema(value_type = String)]` on each field that holds one |
| `ConsoleConfig::File(PathBuf)` | The `PathBuf` again | `#[schema(value_type = String)]` on the variant |

Seven attributes in all. In `naos-api` each is written
`#[cfg_attr(feature = "openapi", schema(...))]`, so the VMM sees none of
them.

What came out right with no help:

- `ConsoleConfig`, the string-or-object, is a `oneOf` of the string
  `"stdio"` and an object with a required `file`. The TypeScript
  generator turned it into `"stdio" | { file: string }`.
- `deny_unknown_fields` became `"additionalProperties": false`.
- A field with a `serde` default is not in `required`.
- `rename_all = "lowercase"` enums are string enums with the right
  words.
- Doc comments became descriptions.

What to know:

- **It is OpenAPI 3.1**, not 3.0. An optional field is
  `"type": ["string", "null"]`. Both generators tried accepted it. A
  generator that only reads 3.0 will not.
- **An `Option` is described as nullable and not as absent.** The Go
  client therefore sends `"cmdline": null` where the Rust types would
  leave the field out. `serde` reads both the same way, so it works. It
  is a little noisier than it need be.
- **Default values are not in the document.** A reader sees that
  `memory_mib` is optional and not that it is 128.
- **The document is the same on every run** (`cmp` of two runs), with
  the `preserve_order` feature. 8 kB for five types and four paths.
- **Streamed routes** (events, a followed console) can be listed in the
  document but it cannot say what flows on them.

### 4. A Rust client over the Unix socket

Works, with `hyper`'s connection API over a `tokio::net::UnixStream`,
about thirty lines and no HTTP client crate. A streamed response is
followed frame by frame as it is sent:

```text
status 200 OK content-type Some("text/event-stream")
[    0 ms] event: tick
[  252 ms] event: tick
[  502 ms] event: tick
[  752 ms] event: tick
```

The growing body behaved the same, a line each 250 ms. `curl -N
--unix-socket` follows both too.

### 5. Generated clients

Both worked against the running server.

- **Go**, `oapi-codegen`: types and a client from the document. The only
  code of ours was a `DialContext` that connects to the Unix socket, so
  the generated client ran over the socket. It listed the VM and read
  the `404`'s body as the error type.
- **TypeScript**, `openapi-typescript` with `openapi-fetch`: types that
  pass `tsc --strict`, and the same two calls, over TCP.

One thing that is not about our document: `openapi-typescript` 7 fails
with TypeScript 7 and needs TypeScript 5.

### 6. Cost

Much less than expected.

| Measure | Value |
| --- | --- |
| Crates in the spike's lock file | 64 |
| Crates in naos's lock file today | 52 |
| Crates `utoipa` brings (all of them, the derive macro included) | 19, most already there for `serde` |
| Release build with nothing cached, Rust 1.92, 16 threads | 14 s |
| Server binary, release | 3.2 MB, 2.2 MB stripped |
| Client binary, release | 1.6 MB |
| `cargo deny check` with the repository's `deny.toml` | advisories, bans, licenses and sources all ok |
| `cargo check` with Rust 1.92 | passes |

`cargo deny` gave one warning, two versions of `windows-link`, which is
not built on Linux.

### 7. Things found on the way

- **A body that does not parse is answered `422`** by `axum`'s `Json`
  extractor, with a plain-text reason. DESIGN-0007 says `400` with the
  JSON error body. The manager needs its own extractor, or a rejection
  handler, to give that.
- **`CacheMode` and `EngineKind` derive `clap::ValueEnum`** in
  `naos-linux`, because they are also flags. Moved to `naos-api` as they
  are, they would bring `clap` into the shared crate.
- **`axum` writes a path parameter as `{name}`**, which is also how
  OpenAPI writes it, so a route and its document can share one string.
- **`utoipa`'s paths are attributes on the handlers**, which live in
  `naos-manager`, while the types live in `naos-api`. The document is
  therefore put together in `naos-manager`, from schemas that `naos-api`
  provides.

<!--docz:findings:end-->

<!--docz:conclusion:start-->
## Conclusion

**Answer:** Yes, to all six.

The stack works as DESIGN-0007 assumes. The risk IMPL-0007 named first,
that the OpenAPI document could not be made from the definition types,
did not come about: it took seven attributes and no change of type or of
file format. The cost IMPL-0007 feared, a dependency tree several times
the VMM's, was wrong: twelve more crates than naos has today.

No replacement is needed for any part.

<!--docz:conclusion:end-->

<!--docz:recommendation:start-->
## Recommendation

Go on to Phase 1 with the stack as designed. Carry these into the plan:

1. **Phase 1:** the OpenAPI attributes are `cfg_attr` on fields, and
   `Cidr` and `Mac` get none of their own. Say so in the task.
2. **Phase 1:** decide how `CacheMode` and `EngineKind` are flags without
   `clap` in `naos-api`. The same pattern answers it: derive `ValueEnum`
   behind a feature that only `naos-linux` turns on.
3. **Phase 3:** the OpenAPI document is assembled in `naos-manager`, and
   `naosd openapi` prints it from there. `naos-api` provides schemas.
4. **Phase 3:** a rejection handler, so that a bad body is `400` with the
   error body.
5. **Phase 3:** the client is `hyper` over a `UnixStream`. No HTTP client
   crate is needed for the Unix socket.
6. **Phase 3 and later:** the document is OpenAPI 3.1. Say so where
   generated clients are mentioned.
7. **The plan's risks:** strike the two that this answered.

Not looked at, and still to be found out when they are built: TLS and a
token on the TCP listener, and how `axum` behaves when a client of a
streamed route stops reading.

<!--docz:recommendation:end-->

<!--docz:references:start-->
## References

- IMPL-0007, `docs/impl/0007-naos-manager.md`, Phase 0
- DESIGN-0007, `docs/design/0007-naos-manager.md`, question 18
- The spike: branch `spike/impl-0007-stack`, directory `spike/`
- `crates/naos-linux/src/config.rs`, `virtio/net.rs`, `virtio/block.rs`:
  the types that were copied

<!--docz:references:end-->
