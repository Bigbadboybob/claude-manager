# Successor checkpoint compatibility

The successor feature keeps the existing checkpoint fingerprint, frame and
v2/v3 model layout. Only cached `Name` records use MessagePack maps with
`checkpoint_successor_version: 1`. Older name decoders accept those maps and
ignore unknown fields. Rewriting a checkpoint with an older decoder drops the
successor fields and version marker.

An upgraded reader checks that marker during its existing cached-event
validation walk. For names without it, only cached `identity.update` records
can replace the cached name, and only at the same or a newer revision. Message
bodies, memberships, read cursors, receipts and conversations are not replayed.
No journal or event replay is added; existing anchor and integrity checks remain.
The open remains a checkpoint
hit; `identity_rebuilt=N` reports the number of names repaired. Checkpoints
already written by the upgraded reader report zero. No operator rebuild command
or store migration is needed on upgrade or rollback/re-upgrade.

Tests cover old checkpoints before any successors exist, a frozen older name
decoder rewriting both startup and periodic checkpoints after a successor is
set, and a clear followed by another rollback/re-upgrade. They assert
`checkpoint=hit`, `journal_read=0`, bounded metadata-only decoding and equality of
the remaining store projections. The original v2 byte compatibility cases with
an empty name directory remain unchanged.

## Synthetic open-time comparison

The lease-only fixture generator writes 1,000,000 ordinary messages plus 128
named participants and bootstrap metadata, then builds a checkpoint using the
frozen pre-feature v2 model encoder. It uses a new disposable state root,
not a copy of production data. Timing probes open that same checkpoint with:

- the pre-feature reader at `7b3e229b`;
- the rejected fingerprint-bump reader at `0f563984`;
- the revised reader on this branch.

Readers use Rust 1.99.1, the same unoptimized development profile with debug
symbols disabled, and the same d7 lease (4 logical CPUs, 28 GB). The normal readers run
in alternating order, three fresh processes each. These are synthetic timings,
not a prediction of production startup time. The checkpoint digest is checked
before and after the reader comparisons to ensure that it was not rewritten.

To create a fixture on a compute lease, with a private target directory:

```sh
CM_CHECKPOINT_BENCH_ROOT=/tmp/cm-test-target/successor-million \
CM_CHECKPOINT_BENCH_EVENTS=1000000 \
scripts/cm-test-isolated cargo test -p cm-daemon --lib \
  successor_old_checkpoint_million_event_fixture -- --ignored --nocapture
```

Build `cargo build -p cm-daemon --example messaging-checkpoint-open` for each
reader source, then run each binary through `scripts/cm-test-isolated`, passing
the fixture root. The probe refuses roots without the
`DISPOSABLE_CHECKPOINT_BENCH` marker. Retain timing logs and remove the fixture
and private build targets when the comparison finishes.

Measured on 2026-12-12, lease `6bd1671d-e99c-4817-9f24-92ee98a5b34d`:

| Reader | Open time, seconds | Journal entries replayed |
| --- | --- | --- |
| Pre-feature `7b3e229b` | 76.421, 75.352, 75.471; median **75.471** | 0 |
| Rejected `0f563984` | **167.088** (one trial) | 1,000,261 |
| Revised reader | 77.218, 76.595, 76.304; median **76.595** | 0 |

The fixture contains **1,000,261 events**, 128 names and a **2,159,044,841-byte**
old-format checkpoint. Every revised open reported `checkpoint=hit`,
`identity_rebuilt=128` and `journal_read=0`. The measured revised median is
1.124 seconds (1.49%) above the pre-feature median on this fixture, versus the
full replay forced by the rejected fingerprint bump. The fixture's initial
uncached full open took 190.872 seconds; the rejected-reader measurement above
is the direct comparison against the same already-built old checkpoint.

The separate compatibility test reports `identity_rebuilt=0` for current
checkpoints, and verifies set/clear recovery after a genuine older decoder drops
the new fields. The full messaging suite passed 334 tests (9 ignored probes),
including 21 focused checkpoint tests; workspace `cargo check` passed with a
private target directory. Raw timing and validation logs are retained under
`/home/lucas/.local/share/cm-successor-pointer-review-20261212/` until review and
merge. The synthetic store and build targets are disposable.
