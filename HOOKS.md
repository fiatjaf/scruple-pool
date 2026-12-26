# `scruple-mm-hook-v1`: sidechain hooks for scruple mining pools

A sidechain node uses this small HTTP JSON API to get a scruple mining pool to

1. **merge-mine** it: commit the node's next block hash in the coinbase of every block the pool mines, and hand back an `AuxProof` whenever a share meets the sidechain's target;
2. **vote** on its drivechain slot the way it wants, in every block the pool mines.

Three parties are involved:

- the **sidechain node** (run by the sidechain operator) is the HTTP **client**;
- the **pool** is the HTTP **server**; and
- the pool's **scruple node** builds templates when the pool calls `get_block_template` over RPC.

The pool never connects to the sidechain node. The sidechain node makes all the HTTP calls, and the pool returns proofs as replies to the sidechain node's long-poll.

| endpoint                         | called by             | what it is for                                              |
| ---                              | ---                   | ---                                                         |
| `POST /mm/v1/work`               | sidechain node → pool | push the block hash to commit and how to vote               |
| `GET /mm/v1/proofs`              | sidechain node → pool | long-poll for `AuxProof`s the pool found for this sidechain |
| `POST /mm/v1/proofs/<id>/result` | sidechain node → pool | tell the pool whether it accepted a proof                   |

### Hooks and the bearer token

The pool has one **hook** per drivechain slot (0-5), each with its own generated **token**. The pool admin gives a slot's token to the operator of the sidechain pegged to that slot. In the pool's web interface the admin can also name each hook, replace its token, disable it, or stop merge-mining its hash (`merge_mine`). There are no hooks to create, and nothing else needs configuring on the pool side.

The token is the hook's credential, not a chain identifier. Because one pool serves many sidechains, every `/mm/v1/*` request must carry the caller's token as `Authorization: Bearer <token>`. The pool looks up the enabled hook with that token and uses that hook record to:

- store the caller's current work and votes separately from every other hook's;
- return only proofs belonging to that hook, and accept result reports only for that hook's proofs;
- enforce the hook's `merge_mine` permission, and that it only votes on its own slot;
- reject requests whose token is unknown or belongs to a disabled hook with `401`.

The `chain_id` in the `POST /mm/v1/work` body is the chain whose block is being merge-mined; it is payload data, not authentication. The bearer token is separate from it and is what tells the pool *which hook is calling*. Keep the token secret: anyone who has it can act as that hook within its configured permissions.

One pool can serve many sidechains: the coinbase commits to all of their hashes at once through the aux tree in scruple's `MERGE_MINING.md`.

## How the pool uses pushed work

Neither votes nor merge-mining are node state. The pool passes both straight into its scruple node's `get_block_template` RPC:

```json
{
  "address": "<pool reward address>",
  "votes": [{ "slot": 1, "vote": "up", "bundle": "3f9a...c21e" }],
  "merge_mine": { "miner_pk": "<pool key P>", "aux": [{ "chain_id": "...", "block_hash": "..." }], "amount": 5000 }
}
```

The scruple node builds the treasury tx casting those votes, and a coinbase paying `amount` to `1-of-2 {P, DC_M(aux_root)}` and the rest to the pool. Whatever a sidechain pushes shows up in the very next template the pool builds.

## Transport

- The sidechain node sends HTTP/1.1 (or HTTPS behind a proxy) JSON requests to the pool's base URL, e.g. `http://pool.example:8334`.
- Every `/mm/v1/*` request carries `Authorization: Bearer <token>`, where `<token>` is the hook token the pool admin handed to this sidechain's operator. Requests with an unknown or disabled hook token get `401`.
- The pool admin interface uses a separate admin token; sidechain nodes never use it.

## `POST /mm/v1/work`

Called by the **sidechain node** to tell the pool what to commit and how to vote, replacing whatever this hook pushed before:

```json
{
  "protocol": "scruple-mm-hook-v1",
  "chain_id": "84f163f2f3f84fb021b39c38c55ce7197d6ab8420c47185000987d1886d5990e",
  "name": "toychain",
  "block_hash": "a9cd0bd34f685991fa317976878ce65aced5111c71859f0ec7a9b9f76806ac48",
  "target_bits": 537133055,
  "reward": 250,
  "deposits": 1,
  "votes": [
    { "slot": 1, "vote": "up", "bundle": "3f9a...c21e" }
  ]
}
```

| field         | meaning                                                                                                                    |
| ---           | ---                                                                                                                        |
| `protocol`    | must be `"scruple-mm-hook-v1"`                                                                                             |
| `chain_id`    | the chain's 32-byte id (hex), as used in `aux_leaf(chain_id, block_hash)`                                                  |
| `name`        | display name (optional)                                                                                                    |
| `block_hash`  | 32-byte hash (hex) of the candidate block to commit, or `null` when there is nothing to mine right now (votes still apply) |
| `target_bits` | the chain's proof-of-work target, in scruple's compact format                                                              |
| `reward`      | what the candidate pays its miner, in the sidechain's smallest unit (0 if missing)                                         |
| `deposits`    | how many deposits the candidate credits (0 if missing)                                                                     |
| `votes`       | at most one vote, on the hook's own slot (see below)                                                                       |

Reply:

```json
{ "ok": true, "hook": "toychain", "stale_secs": 30, "merge_mine": true, "slot": 1, "job_height": 1042 }
```

- **Only blocks worth mining are committed:** the pool leaves `block_hash` out of the coinbase unless `reward` or `deposits` is above 0. Votes count either way.
- **Push whenever something changes:** a new candidate (new tip, new txs) or a different vote.
- **Push at least every `stale_secs / 3` anyway.** Unchanged pushes are a heartbeat. Work not refreshed for `stale_secs` (30 s by default) is dropped: its hash leaves the coinbase and its votes stop counting.
- **Keep every candidate you push for a couple of minutes**, since a proof can arrive for any of them.
- `merge_mine` echoes whether the admin lets this sidechain's hash be committed, and `slot` is the drivechain slot the token belongs to.
- A push voting on any other slot is rejected with `400`: the node is using another slot's token, or was started with the wrong `--slot`.

### Votes

```json
{ "slot": 1, "vote": "up", "bundle": "<bundle id, 64 hex>" }
{ "slot": 1, "vote": "down" }
{ "slot": 1, "vote": "abstain" }
```

These are exactly `get_block_template`'s `votes` entries:

- `up` names the peg-out candidate by its bundle id (the hash of its receivers, as `drivechain_info` shows it), not by index, since indices shift as candidates come and go. While no live candidate has that id, the template abstains.
- `down` votes against every candidate in the slot. `abstain` leaves them alone.
- Votes are BIP-300 style: up on one candidate is down on the others.

The pool only uses a vote if the slot's policy is `hook`, the default. The admin can instead fix any slot to a manual `abstain`, `down` or `up` (on a bundle id).

## `GET /mm/v1/proofs?after=<id>&wait=<secs>`

Called by the **sidechain node** to long-poll the pool for proofs of this hook's candidates with id above `after`. The pool answers as soon as there is at least one, or after `wait` seconds (at most 60) with an empty list. The pool does not call out to the sidechain node; this response is how a proof is delivered.

```json
{
  "proofs": [
    {
      "id": 17,
      "block_hash": "a9cd0bd3...",
      "aux_proof": "<hex AuxProof>",
      "scruple_height": 1042,
      "also_scruple_block": false,
      "found_at": 1797856529
    }
  ]
}
```

`aux_proof` is `scruple::mergemine::AuxProof::to_bytes()` in hex. It carries the scruple header, coinbase, merkle branches, `P` and the aux branch, so a node needs only `AuxProof::verify_commitment(chain_id, block_hash)` plus a RandomX check of the header against its own target.

Keep the highest `id` seen and pass it as `after` next time. On startup, a sidechain that doesn't persist it can call with `wait=0` once and start from the highest id returned, skipping proofs for candidates it no longer has.

A proof means the hash met `target_bits`. It can also have met scruple's target, in which case `also_scruple_block` is true and both chains share one header.

## `POST /mm/v1/proofs/<id>/result`

Called by the **sidechain node** after it processes a proof from `GET /mm/v1/proofs`, to tell the pool what became of that proof. It is optional, but the pool only shares a sidechain's coins with its miners for proofs reported as accepted:

```json
{ "accepted": true, "reason": "new tip" }
```

The first answer for a proof stands, and later ones are ignored.

## Reference implementation

`sidechain-core` in the `sidechains` workspace speaks this protocol with `toychain node ... --pool http://pool:8334 --pool-token <token> --pool-account <account>`. `--pool-token` is the hook token from the pool admin; `--pool` is the pool's base URL. Block fees go to `--pool-account`, which should be the pool's account for that slot (see "sharing merge-mining profits" in README.md).

As the client, `toychain node` calls all three endpoints: it pushes its next candidate and its slot vote to `POST /mm/v1/work` every second when they change, and every 10 s otherwise; it long-polls `GET /mm/v1/proofs`; and it reports each proof with `POST /mm/v1/proofs/<id>/result`. The vote is up on the candidate whose bundle is the chain's next one (its oldest pending withdrawals), down if candidates exist but none is, and abstain otherwise. It publishes the blocks the proofs complete.
