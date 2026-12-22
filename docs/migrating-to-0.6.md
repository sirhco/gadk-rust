# Migrating to gadk 0.6

gadk 0.6 uses [jiff](https://docs.rs/jiff) instead of chrono for dates and times. Every public API
that took or returned a chrono type now takes or returns a jiff type.

The reason is that chrono is no longer maintained
([RUSTSEC-2026-0543](https://rustsec.org/advisories/RUSTSEC-2026-0543.html)). With its default
features, gadk no longer depends on chrono. [Where chrono remains](#where-chrono-remains) lists the
features that still do.

Stored data needs no migration, except PostgreSQL rows dated after year 9999. The times gadk writes
to JSON, databases and BigQuery keep the text and precision they had in 0.5.x, apart from the limits
in [What behaves differently](#what-behaves-differently).

The release also updates rmcp, the MCP library, from 3.9 to 3.16. If you use MCP servers, read
[MCP](#mcp) too.

## Replace the types

Most of the work is in two types: an instant is now `jiff::Timestamp`, and a duration that was a
chrono `TimeDelta` is now `jiff::SignedDuration`. APIs that use `std::time::Duration` have not
changed. jiff is re-exported as `gadk::jiff`, so you do not have to add it to your manifest. If you
do add it, use version 1; types from jiff 0.2 are different types.

The examples below use `gadk::jiff::{SignedDuration, Timestamp}`,
`gadk::platform::time_text::{self, Fraction}` and `gadk::platform::time_unix`. They are also in
[`crates/gadk/examples/migrating_to_0_6.rs`](../crates/gadk/examples/migrating_to_0_6.rs).

```rust
let now: Timestamp = Timestamp::now();
let yesterday = now - SignedDuration::from_hours(24);
let elapsed: SignedDuration = now.duration_since(yesterday);
println!("{} s", elapsed.as_secs());
```

Functions, fields and constructors keep their names and the order of their arguments; only the time
types change. `Timestamp` is `Copy`, so two functions that took a reference now take the value:
`gadk::platform::go_format_rfc3339_nano` and `gadk::session::state_util::go_rfc3339_nano`. The first
also accepted a time in another time zone; for that, use the new `go_format_rfc3339_nano_offset`.

If you implement a gadk trait or pass a clock such as `TimeProvider`, change the time types in your
signatures in the same way.

The table lists the replacement for each chrono type and call.

| chrono | jiff or gadk |
|---|---|
| `DateTime<Utc>` | `jiff::Timestamp` (is `Copy`; take it by value) |
| `TimeDelta`, `chrono::Duration` | `jiff::SignedDuration` |
| `Utc::now()` | `Timestamp::now()` |
| `DateTime::<Utc>::default()`, `DateTime::UNIX_EPOCH` | `Timestamp::UNIX_EPOCH` |
| `DateTime::<Utc>::MIN_UTC` / `MAX_UTC` | `Timestamp::MIN` / `Timestamp::MAX` |
| `DateTime::from_timestamp(s, n)` → `Option` | `time_unix::from_unix(s, n)` → `Option` |
| `DateTime::from_timestamp_micros(us)` → `Option` | `time_unix::from_micros(us)` → `Option` |
| `t.timestamp()`, `.timestamp_millis()`, `.timestamp_micros()` | `time_unix::secs(t)`, `millis(t)`, `micros(t)` |
| `t.timestamp_subsec_nanos()`, `t.nanosecond()` | `time_unix::subsec_nanos(t)` |
| `t.timestamp_nanos_opt()` → `Option<i64>` | `i64::try_from(t.as_nanosecond()).ok()` |
| `a - b`, `a.signed_duration_since(b)` | `a.duration_since(b)` |
| `t + d`, `t - d` | the same operators |
| `t.checked_add_signed(d)` → `Option` | `t.checked_add(d).ok()` |
| `t.checked_sub_signed(d)` → `Option` | `t.checked_sub(d).ok()` |
| `TimeDelta::days(n)` / `hours` / `minutes` | `SignedDuration::from_hours(24 * n)` / `from_hours` / `from_mins` |
| `TimeDelta::seconds` / `milliseconds` / `microseconds` / `nanoseconds` | `from_secs` / `from_millis` / `from_micros` / `from_nanos` |
| `TimeDelta::try_seconds(n)` / `try_minutes` / `try_hours` / `try_days` → `Option` | `time_unix::duration(n, 1)` / `(n, 60)` / `(n, 3_600)` / `(n, 86_400)` → `Option`, same limits |
| `d.num_nanoseconds()` → `Option<i64>` | `i64::try_from(d.as_nanos()).ok()` |
| `SubsecRound::trunc_subsecs(t, 6)` | `time_unix::from_micros(time_unix::micros(t)).unwrap_or(t)` |
| `TimeDelta::zero()`, `TimeDelta::MAX` | `SignedDuration::ZERO`, `SignedDuration::MAX` |
| `d.num_seconds()`, `num_minutes()`, `num_hours()` | `d.as_secs()`, `as_mins()`, `as_hours()` |
| `d.num_milliseconds()`, `num_microseconds()` | `d.as_millis()`, `d.as_micros()` (both `i128`; use `i64::try_from`) |
| `d.to_std()` → `Result` | `std::time::Duration::try_from(d)` |
| `TimeDelta::from_std(d)` → `Result` | `SignedDuration::try_from(d)` |
| `DateTime::<Utc>::from(system_time)` | `Timestamp::try_from(system_time)` (fallible) |
| `SystemTime::from(t)` | `SystemTime::try_from(t)` (fallible) |

## Read and write time text

Use `gadk::platform::time_text` to get the same text as in 0.5.x. `format` writes 0, 3, 6 or 9
digits after the decimal point, the fewest that lose nothing; `format_with` writes the number you
ask for.

```rust
let t = time_text::parse("2026-01-02T03:04:05.1Z").unwrap_or(Timestamp::UNIX_EPOCH);
assert_eq!(time_text::format(t), "2026-01-02T03:04:05.100Z");
assert_eq!(
    time_text::format_with(t, Fraction::Secs),
    "2026-01-02T03:04:05Z"
);
```

There are two parsers. `parse` accepts strict RFC 3339, as chrono's `DateTime::parse_from_rfc3339`
did. `parse_relaxed` also accepts what chrono's `str::parse::<DateTime<Utc>>()` and serde support
did, such as `2026-01-02 03:04:05 UTC` and `+0000`.

jiff's own text is different. For the time above, jiff's `Display` and serde support write
`2026-01-02T03:04:05.1Z`, and its parser accepts other forms. This matters in two places:

- A field of your own struct. If its JSON must not change, put
  `#[serde(with = "gadk::platform::time_text")]` on a `Timestamp` field. On an `Option<Timestamp>`
  field, use `#[serde(default, with = "gadk::platform::time_text::option")]`; without `default`, a
  missing field is an error.
- A `Timestamp` inside `serde_json::json!`. It still compiles, but writes jiff's text. Write
  `time_text::format(t)` instead.

## Convert to and from Unix time

`gadk::platform::time_unix` converts through Unix time and rounds down, as chrono did. jiff's own
`as_second`, `as_millisecond` and `as_microsecond` round toward zero, so they give a different
number for a time before 1970 that has a fraction.

```rust
let (secs, nanos) = (time_unix::secs(t), time_unix::subsec_nanos(t));
assert_eq!(time_unix::from_unix(secs, nanos), Some(t));
```

## Convert your own chrono values

You can keep chrono in your own code and convert where you call gadk. From a
`chrono::DateTime<Utc>` named `c`:

```rust,ignore
// chrono to gadk
let t = time_unix::from_unix(c.timestamp(), c.timestamp_subsec_nanos());
```

The result is an `Option`. It is `None` only for a chrono value inside a leap second, whose
nanoseconds are 1,000,000,000 or more. A time that `Timestamp` cannot hold becomes `Timestamp::MIN`
or `Timestamp::MAX`.

From a `Timestamp` named `t`:

```rust,ignore
// gadk to chrono
let c = chrono::DateTime::from_timestamp(time_unix::secs(t), time_unix::subsec_nanos(t));
```

This result is an `Option` too, but it is always `Some`, because chrono holds every `Timestamp`.

## What behaves differently

### Times

- **The range is smaller.** The latest time is `9999-12-30T22:00:00.999999999Z`
  (`Timestamp::MAX`) and the earliest is `-9999-01-02T01:59:59Z` (`Timestamp::MIN`). A later or
  earlier time that gadk reads from text, a number or a store, or computes as an expiry, becomes
  that limit; text that 0.5.x refused is still an error. So `9999-12-31T23:59:59Z`, often used for
  "never", reads as `Timestamp::MAX`. If you compare with that value, compare with `Timestamp::MAX`
  instead. The TTL of a Firestore session is also capped there.
- **`t + d` and `t - d` panic outside that range.** chrono panicked too, but only at about year
  ±262,000. When a value comes from a user, a request or a store, use `checked_add` and
  `checked_sub`, or `time_unix::saturating_sub`, which stops at the limit.
- **Leap seconds read as second 59.** Where 0.5.x accepted `23:59:60.5` and kept the 60, it now
  reads as `23:59:59.5`.
- **Unusual time text in SQLite.** SQLite rows written by gadk read as before, within the range
  above. If something else writes to your session tables, note two changes: a date and time with
  nothing, or a tab or newline, between them is now refused, and a space before a `-` or `:` in the
  date or time, or a lowercase `t` between them, is now accepted.
- **PostgreSQL rows after year 9999 no longer load.** 0.5.x could write such a session or event
  time; 0.6 returns an error when it reads the row. SQLite reads such a row as `Timestamp::MAX`. If
  you have such rows, correct them before you upgrade.
- **An unknown `TZ` now means UTC.** When the environment variable `TZ` names a time zone that does
  not exist, or is `localtime`, local times are in UTC; 0.5.x used the zone of the machine. This
  affects, for example, the names of deploy folders, the default Agent Engine display name and the
  time stamps in the launcher's log. Set `TZ` to a name such as `America/Chicago`, or remove it.

### Text

- **Errors that contained chrono's wording** for a time that cannot be read now say
  `invalid timestamp "<the text>"` instead, for example in `gadk-session`, `gadk-firestore` and
  `gadk-cloudtrace`. Change any code that matches on the old wording.
- **`SignedDuration` prints differently.** 90 seconds is `PT1M30S` with `{}`; chrono wrote `PT90S`.
  If you print a duration for a person or another program, format it yourself, for example from
  `as_secs()`.
- **`Timestamp` prints differently.** `{}` writes `2026-01-02T03:04:05.1Z`; chrono wrote
  `2026-01-02 03:04:05.100 UTC`.
- **`Debug` text follows jiff** for every public type that holds a time, for example `UserToken`.
  The Agent Engine log lines of `gadk-server` that print an event (`Processing event: …` and
  `Failed to convert: …`) change with it.

### YAML

This concerns you if you use `GoValue` from `gadk-goyaml`, or from `gadk-configurable`, which
re-exports it; the `gadk` crate does not expose it. `GoValue::Timestamp` now holds a `YamlTimestamp`
instead of a `chrono::DateTime<FixedOffset>`. `gadk-goyaml` and `gadk-configurable` both export that
type. It keeps the date, time and offset as written, including dates up to `9999-12-31`, and
compares by instant. Create one with `YamlTimestamp::new` and read it with `datetime()`, `offset()`
and `to_rfc3339_nano()`. `to_timestamp()` returns `None` when a `Timestamp` cannot hold the instant.
It has no `Display`, `Default` or `Hash`.

## MCP

- **Protocol versions rmcp does not know are refused.** Connecting to a server that answers
  `initialize` with another version now fails with `no compatible protocol version`. rmcp knows
  `2024-11-05`, `2025-03-26`, `2025-06-18`, `2025-11-25` and `2026-07-28`. A server that answers
  `2024-10-07`, for example, worked before. Update such a server. If you cannot, ask for exactly the
  version it answers: deserialize that text to a `ProtocolVersion` and set it in
  `Config::client_info`. Over HTTP this works for dated versions before `2026-07-28`. For a later
  date, or a name such as `draft`, rmcp sends no session id, so a server that requires its session id
  still cannot be used.
- **The HTTP content type must match.** A server must answer requests with
  `application/json` or `text/event-stream`. Parameters such as `charset` are fine. Other types that
  only start with one of these, such as `application/json-rpc`, worked before and now fail with
  `Unexpected content type`. Correct the content type on the server.
- **Set the protocol version in your own `client_info`.** If you fill in `Config::client_info`, add
  `.with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)`. `ClientConfig::new` alone asks
  for `2026-07-28`. rmcp 3.16 sends no session id at that version, so a server that accepts it and
  requires its session id refuses the requests that follow.
- **The default client asks for `2025-11-25`.** 0.5.x asked for `2026-07-28`. You do not have to do
  anything.
- **One kind of server cannot connect any more.** A server that answers `2026-07-28` whatever the
  client asks for, and also requires its session id, does not work with rmcp 3.16. `client_info`
  does not help; the server has to change.
- **Elicitation.** The default client does not support elicitation and does not declare it. A server
  that asks anyway now gets an error instead of the answer `decline`.
- **Custom transports.** If you implement rmcp's `Transport`, note that rmcp may now drop the future
  that `send` returns before it finishes. Dropping it must not leave half a message on the wire.

## Cargo features you may have to turn on

Cargo turns on a feature of a shared dependency when any crate in the build asks for it. With 0.5.x
your code could use the following without asking for it. Now turn on the features that your own code
uses:

- chrono's `serde`, and chrono's default features, such as `clock` (for `Utc::now()` and
  `Local::now()`) and `std`, if your manifest lists chrono with `default-features = false`. Some of
  the features listed under [Where chrono remains](#where-chrono-remains) still turn these on, but do
  not rely on it.
- sqlx's `chrono`, if you use gadk's `database` feature and your own queries use chrono types. gadk
  now turns on sqlx's `time` feature, and with both on, sqlx's `query!` macros prefer `time`. To
  keep chrono there, set `date-time = "chrono"` under `[macros.preferred-crates]` in `sqlx.toml`,
  which needs sqlx's `sqlx-toml` feature.
- rmcp's `chrono`, if you use `Annotations::for_resource` or `with_timestamp` from
  `gadk::mcp::rmcp`.
- rmcp's `skill-digest`, if you use `sha256_digest`, `SkillIntegrityError`, or the methods
  `from_bytes` and `verify` of `SkillResource`.
- schemars' `chrono04`, if you derive `JsonSchema` for a type with a chrono field. rmcp 3.9 turned it
  on together with its `server` or `schemars` feature; rmcp 3.16 does so only when its `chrono`
  feature is on too. schemars 1.2 has no support for jiff 1, so use a `String` field for a time in
  a tool's parameters or result.

rmcp's `chrono` feature is one of its defaults. If your manifest lists rmcp without
`default-features = false`, it is already on.

## Where chrono remains

These gadk features still bring chrono into the build, because libraries they need require it:

| Feature | Needs chrono for |
|---|---|
| `a2a`, `launcher`, `agentengine`, `agentregistry` | the A2A crates (`a2a-lf` and its companions) |
| `agentanalytics` | Arrow (`arrow-array`) |

If you use gadk's crates on their own, without the `gadk` crate, these bring chrono in by default:
`gadk-a2a`, `gadk-agentanalytics`, `gadk-agentregistry` and `gadk-launcher`. `gadk-configurable` does
so only with its `conformance` feature.

The message types of the A2A crates keep their chrono fields, so you still need chrono to set or read
a time in them. gadk's own types in these features use jiff.

chrono also comes back when your application turns it on elsewhere, for example with the `chrono` or
`auth` feature of rmcp, rmcp's default features, or the `chrono` feature of sqlx. To see what brings
it in, run `cargo tree -i chrono`.
