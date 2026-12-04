# fernn changes

Three changes on top of upstream `slay3rd-rc22-forensics`. None affects
consensus or state on a running chain.

## What was updated

1. **Query fast path.** Read-only contract queries skip a code check that was
   repeated on every call.
2. **`query_threads`.** Contract queries get their own threads instead of
   sharing two with consensus. Config: `query_threads = N`, off by default.
3. **Devnet genesis fix.** Since rc21 the built-in devnet genesis writes its
   deployer address as `jclaw1...`, but a chain below the cutover height
   (9,780,000) only accepts `juno1...`, so a new devnet stopped at block 0
   with `InvalidPrefix("jclaw", "juno")`. It now uses the prefix in force.
   New chains only: a node with existing chain data never runs genesis, so
   updating a node on an existing chain is not affected. Networks that start
   from a genesis file are not affected either.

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

