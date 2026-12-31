# Development

## How the code is laid out

- `src/net`: the Source 2013 netchannel client (protocol 24): anonymous handshake, header and
  checksum, split packets, Snappy and LZSS compression, reliable reassembly, signon messages. The
  server is spoken to on whichever address answers the challenge: one on the same host behind
  Docker answers from the bridge gateway.
- `src/session.rs`: the signon state machine, reliable send/ack, tick acks every 100 ms, the
  silence timeout (15 s) and in-place map changes. The same driver runs live and over captures. A
  reliable message goes again only when the server's ack shows it lost, never on a timer.
- `src/watch.rs`: the loop around a session: which build to offer, reconnecting, stopping.
- `src/decode`: [tf-demo-parser](https://codeberg.org/demostf/parser) parses each message stream
  with the same-build send tables; `extract/` turns its game state into the JSON of
  [output.md](output.md).
- `src/output`: the types of every JSON line.
- `src/relay`: the relay ([relay.md](relay.md)); `relay/play` plays demos.
- `src/demo`: reading and recording `.dem` files.

## Checks

Install Rust with [rustup](https://rustup.rs). `rust-toolchain.toml` picks stable with `rustfmt`
and `clippy`; older Rust versions aren't supported. [mise](https://mise.jdx.dev) installs the
other programs the checks use: `mise.toml` pins each version and `mise.lock` its checksums
(`mise lock` after a change there).

```
mise run setup          # once per clone: the tools and the git hooks
mise run check          # the quick checks: the first two below, cargo-machete, actionlint, zizmor
mise run test           # those, then the tests, the docs and cargo-deny
```

CI (`.github/workflows/ci.yml`) runs:

```
cargo +nightly fmt --all --check                           # format (rustfmt.toml; nightly for import grouping)
cargo clippy --all-targets --locked -- -D warnings         # lint (lint set in Cargo.toml [lints])
cargo test --locked                                        # tests
RUSTDOCFLAGS='-D warnings' cargo doc --no-deps --locked    # the library's docs build
cargo deny check                                           # advisories and licenses (deny.toml)
cargo machete                                              # dependencies no code uses
```

The git hooks ([hk](https://hk.jdx.dev), `hk.pkl`) run `mise run check` before each commit,
repair trailing whitespace and a missing last newline in what is staged, and stop a commit with
merge conflict markers, a file over 500 KB outside `tests/fixtures` or a secret (betterleaks).
`hk check --all` runs them over every file. Dependabot opens weekly update pull requests.

## Tests

Unit tests cover the codec and protocol layers. The rest, all run by `cargo test`:

| file | what it does |
|---|---|
| `tests/captures.rs` | replays SourceTV traffic from a bot server (`tests/fixtures/*.cap`, made with `connect --record`) through the session and decoder, including a map change |
| `tests/golden.rs` | compares a whole replay with its recorded output (`bots_cp_badlands.jsonl.gz`) |
| `tests/payload.rs` | the start of a real pl_upward match (`tests/fixtures/pl_upward.dem`) |
| `tests/flags.rs` | a bball match (`tests/fixtures/ctf_ballin_sky.dem`) |
| `tests/detail.rs` | also a ctf_turbine match (`tests/fixtures/ctf_turbine.dem`), for votes and medic defences |
| `tests/modes.rs` | the starts of pass time, robot and player destruction, special delivery, Mann vs. Machine and territorial control matches |
| `tests/build_follow.rs` | which build a watch offers, against a fake SourceTV that refuses every connect |
| `tests/relay.rs` | clients connected to a relay of a capture |
| `tests/play.rs` | clients connected to a relay playing a demo |
| `tests/cli.rs` | the program itself, from a made-up relay password to `connect --record` and a replay of the recording |
| `tests/sizes.rs` | no source file has more than 600 lines of code |
| `src/recovery.rs` | loses packets on purpose against a fake server that answers requests for full updates |
| `src/hostile.rs` | feeds every parser seeded garbage and corrupted traffic |

Two need something outside the repository, so they are ignored unless asked for:

- `tests/live.rs` checks what recordings cannot show, against a real TF2 server with bots in a
  throwaway Docker container: `cargo test --test live -- --ignored --nocapture`.
  `STVTF_LIVE_UPDATE=1` updates to the current TF2 build, `STVTF_LIVE_IMAGE` picks the image and
  `STVTF_LIVE_SOAK` the seconds it watches (60).
- `tests/smoke.rs` decodes a directory of demos:
  `STVTF_SMOKE_DIR=~/demos cargo test --release --test smoke -- --ignored --nocapture`.

## Fuzzing

- `src/hostile.rs`: `STVTF_FUZZ_ROUNDS=100` multiplies how much it tries and `STVTF_FUZZ_SEED=N`
  picks other inputs. CI does both weekly.
- `fuzz/` holds coverage-guided fuzz targets for the same parsers (`channel`, `client_messages`,
  `decoder`, `demo`, `out_of_band`, `relay_hub`), and for what a relay does with a demo and with
  a handover (`index`, `index_pace`, `handover`). CI runs them weekly too and keeps a crash's
  input as a build artifact. To run one, with nightly Rust and `cargo install cargo-fuzz`:

```
RUSTFLAGS='--cfg fuzzing' cargo +nightly run --manifest-path fuzz/Cargo.toml --bin seed   # the starting inputs
cargo +nightly fuzz run channel
```

The starting inputs go to `fuzz/corpus/`, which is not committed. Those of `demo` are short demos
made from `tc_hydro.dem` and `pov_koth_viaduct.dem`: the header with one small packet each, the
start up to the data tables, and a few data tables alone. An input is a whole demo file.

`index` puts the first 60 packets of `tc_hydro.dem` together as its input says (a packet left out
or twice, a frame with another tick), makes its checkpoints and checks that their caps hold. It is
slow, about one input a second: every input opens the demo twice. `index_pace` gives the same
caps any ticks and checkpoint sizes without a demo, hundreds of thousands of inputs a minute.
`handover` reads its input as the JSON a relay hands the next process, takes the clients in (at
local addresses, whatever it says) and goes on from its checkpoint.

## Tools

- `STVTF_DEBUG` makes the extractor print what it sees: a server class or temp entity class by
  name, `ent:N`, `gameevents`, `convars` or `errors`.
- `cargo llvm-cov` measures coverage.
- `cargo run --example cut_demo -- IN.dem OUT.dem N` cuts a demo after its tick N, counted from the
  demo's start, to make a fixture.
- `cargo run --example add_build -- DEMO BUILD` compiles a TF2 build in (see
  [builds.md](builds.md)).
