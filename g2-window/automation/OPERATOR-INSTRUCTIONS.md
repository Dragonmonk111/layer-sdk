# Seat-12 ceremony — your part is now one command

**What changed:** the deal/ack/log/finalize file-shuffling is gone.
You run one command, it does everything, and at the window you make
one swap. That's the whole ceremony for you.

## Before the window (10 minutes, any time today)

You need: `generate-testnet-keys` (rc22-era binary — link in the group
message), `python3`, and your live `keys.json` path.

```bash
# 1. unpack the ceremony kit next to your keys
tar xzf junoclaw-ceremony-kit.tar.gz && cd ceremony-kit

# 2. emit your share-request if you don't have it anymore (most of us
#    don't — the identity never changes, this re-derives it)
./generate-testnet-keys emit-share-request --keys /path/to/keys.json \
    --name <your-moniker> --p2p <your-public-ip>:7001 \
    --out share-request.json
#    (FFERN: you run keygen-share instead — separate instructions, DM)

# 3. start the agent — that's it. it uploads, downloads, verifies,
#    signs, and stages everything. walk away.
python3 dkg-agent.py \
    --relay http://51.195.201.74:8791 --token <TOKEN-IN-GROUP-MESSAGE> \
    --keys /path/to/keys.json --gtk ./generate-testnet-keys
```

The agent prints what it's waiting for as it goes. It is safe to kill
and re-run — it resumes. When you see `DONE`, your part is finished:
a file `keys.json.g2` sits next to your keys.json, verified and staged.
**Your node keeps running the old key the whole time — nothing about
your live operation changes before the window.**

Safety properties, so you don't have to trust the relay:
- everything you upload is either public or sealed to a recipient's key
- the relay (on ovh-uk1) cannot read your share — it is a mailbox
- the agent never writes your live `keys.json` — only the `.g2` copy
- the group public key does not change (verified at finalize)

## At the window (tomorrow 18:00–19:00 UTC, ~5 minutes)

We stop the chain once. When the coordinator says GO in the group:

```bash
# stop your node (systemd example — use your own supervision)
sudo systemctl stop <your-unit>

# swap in the staged key
cp /path/to/keys.json /path/to/keys.json.g1-bak     # belt
cp /path/to/keys.json.g2 /path/to/keys.json          # suspenders

# swap in the new node.toml (12-peer roster — sent to you at the window)
cp node.toml.g2 /path/to/node.toml

sudo systemctl start <your-unit>
```

Then post `UP` in the group. The chain finalizes when quorum (9 of 12)
is back — typically minutes.

## If anything looks wrong

Do not improvise — post in the group. The rollback is keyed and ready:
restore `keys.json.g1-bak` + old node.toml, restart. Rollback only works
if everyone does it together — never run mixed old/new keys.
