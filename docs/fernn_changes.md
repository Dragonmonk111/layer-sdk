# fernn changes

Two changes on top of upstream `slay3rd-rc22-forensics`. Both are node-local:
no effect on consensus or state.

## What was updated

1. **Query fast path.** Read-only contract queries skip a code check that was
   repeated on every call.
2. **`query_threads`.** Contract queries get their own threads instead of
   sharing two with consensus. Config: `query_threads = N`, off by default.

## Gains

Measured on a Mac, node with `query_threads = 6`.

| | Stock upstream (rc20-era) | Fork |
|---|---|---|
| Simple query, latency | 1.82 ms | 0.13 ms (about 14x) |
| Simple queries per second | 1,040 | 16,400 (about 16x) |
| Signature-checking queries per second | 636 | 2,270 (about 3.6x) |

Block rate did not change under query load.

## Implications

- A node serving contract queries handles far more of them, and the load no
  longer competes with consensus for threads.
- Validators stay compatible: transactions run the original code.
- Simple queries stop scaling at about 16,400/s because of a lock in the
  contract VM (`lib/cosmwasm`). Not changed here.

