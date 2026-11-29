# W8 acceptance on two machines

`scripts/w8-acceptance.sh` produces the evidence for row 7 of the phased
rollout in [`docs/specs/cross-machine-collaboration.md`](../specs/cross-machine-collaboration.md)
(§10): two client machines exchange presence, pilot messages, checkpoints
and evidence through one RPP adapter; the refusals of §5 and §6 hold; and a
copy of the host's canonical state passes `cs sessions checkpoint verify`.
Each step writes one JSON file. The files contain no bearer, attachment
proof, host name, URL or absolute path, and `scan` fails if one appears.

## The parties

- **Host**: the machine that runs the adapter, built from the current tree,
  and the demo IdP `cs-oidc-mock`. The adapter pins the IdP's JWKS from disk
  and never dials it. The IdP's signing key is committed in the repository,
  so its tokens can be forged by anyone who has the source; the script binds
  both servers to loopback (`W8_BIND_HOST`, default `127.0.0.1`). The
  attachment proof, not the bearer, is what keeps another local user out.
- **Client A**: runs on the host and dials the adapter directly.
- **Client B**: runs on any other machine that reaches the adapter through a
  forwarded port, for example `ssh -R <port>:127.0.0.1:<adapter-port> <B>`
  opened from the host. Its proof and bearer travel out of band.
- **Client C**: a third identity bound to the same mission, used only to be
  refused the third attachment. It runs on the host.

Every client keeps its profile and file credential store under its own
`<client-dir>/home`; the operator's own `cosmon-remote` profile is not used.
The bearer is passed with `--token`, because a bearer in
`COSMON_REMOTE_TOKEN` selects a credential backend that holds no attachment
proof. It is therefore visible in the process list for the length of each
call; with the demo IdP that discloses nothing an attacker could not mint.

## Prerequisites

On the host: `cs`, `cosmon-remote`, `cosmon-rpp-adapter` and `cs-oidc-mock`
from one build (`cargo build -p cosmon-cli -p cosmon-remote
-p cosmon-rpp-adapter -p cosmon-oidc-testkit --bins`), plus `bash`, `curl`,
`jq`, and `python3` for `local` mode. On B: `cosmon-remote` and `cs` built
from a tree that has `cs sessions checkpoint verify` (W8a), `bash`, `curl`
and `jq`. Point `W8_BIN_DIR` at the directory holding the binaries, or put
them on `PATH`.

## The sequence

Lines marked B run on the second machine; the others run on the host.

```sh
H=<host-dir>; export W8_ADAPTER_PORT=<adapter-port> W8_IDP_PORT=<idp-port>
scripts/w8-acceptance.sh host-up "$H"                # IdP, adapter, mission, 3 bindings
# copy "$H/handoff/B" to B (client.json, proof, token), then open the tunnel to B
scripts/w8-acceptance.sh client A setup <dirA> "$H/handoff/A" http://127.0.0.1:<adapter-port>
B: scripts/w8-acceptance.sh client B setup <dirB> <bundle-B> http://127.0.0.1:<forwarded-port>
scripts/w8-acceptance.sh client C setup <dirC> "$H/handoff/C" http://127.0.0.1:<adapter-port>

scripts/w8-acceptance.sh client A presence <dirA>    # attach, heartbeat, peers
B: scripts/w8-acceptance.sh client B presence <dirB> # attach, heartbeat, peers sees two
scripts/w8-acceptance.sh client C third-attach <dirC>   # attachment_limit
scripts/w8-acceptance.sh client A mailbox-send <dirA>   # send, replay, key_collision
B: scripts/w8-acceptance.sh client B mailbox-receive <dirB>  # one message, ack, ack again
scripts/w8-acceptance.sh client A checkpoint-publish <dirA>  # evidence put, publish w8-A
B: scripts/w8-acceptance.sh client B checkpoint-read <dirB>  # show complete, get, publish w8-B, compare
scripts/w8-acceptance.sh client A checkpoint-compare <dirA>
scripts/w8-acceptance.sh host-snapshot "$H" takeover
scripts/w8-acceptance.sh client A refusal-takeover <dirA>    # 404, empty body
scripts/w8-acceptance.sh host-unchanged "$H" takeover
scripts/w8-acceptance.sh host-revoke "$H" B
B: scripts/w8-acceptance.sh client B after-revoke <dirB>     # binding_revoked
scripts/w8-acceptance.sh host-unchanged "$H" after-revoke-B  # nothing written

scripts/w8-acceptance.sh host-down "$H"
# back up "$H/galaxies/w8/.cosmon/state", restore it on a disposable directory of B
B: scripts/w8-acceptance.sh restore-check <restored-state>   # exit 0, every reference readable;
                                                             # otherwise names each unreadable one
B: scripts/w8-acceptance.sh restore-drill <restored-state>   # one blob removed: named missing
```

`host-revoke` records the snapshot that the last `host-unchanged` compares,
so B's refused calls must happen between the two. `restore-drill` works on
its own throwaway copy of the directory it is given and never changes it.
A bearer outlives a session only for `W8_TOKEN_LIFETIME` seconds (default
3600); `host-token "$H" <role>` mints a new one into the bundle, to be copied
to `<client-dir>/token`.

## Reading the evidence

Each client writes to `<client-dir>/evidence` (or `W8_EVIDENCE`), the host to
`<host-dir>/evidence`, and the restore commands to `./evidence`. A file holds
the step, the role, `verdict` (`pass` or `fail`), every check with its
expected and observed value, and whitelisted projections of the responses:
attachment and binding identifiers, message ids and hashes, evidence digests,
completeness and statuses. Before publishing, gather the files in one
directory and run:

```sh
scripts/w8-acceptance.sh scan <evidence-dir> <file-with-one-secret-per-line>...
```

naming as secret files whatever secrets of the run you still hold (the
bearers; a proof file is removed by `setup` once imported). It also refuses
any JWT-shaped or proof-shaped value, this machine's host name, `$HOME`, any
absolute path and any URL. Exit codes of
every command: 0 every check held, 1 a check failed, 2 usage error or a
missing prerequisite.

## One machine

`scripts/w8-acceptance.sh local <empty-dir>` runs the whole sequence on the
host, with B dialing a loopback relay (`relay`, a plain TCP forward written in
Python) instead of the adapter. It adds a check, read from the relay's own
connection count, that A's presence step opened no relay connection and B's
did; it then scans the evidence with the run's real secrets, and writes
`evidence/summary.json`. `W8_LOCAL_SKIP=host-revoke` leaves the revocation
out; the run must then fail on `after-revoke` and on the nothing-written
check, which is how the script's refusal checks are shown to be able to fail.
`tests/e2e/test_w8_acceptance.py` runs both in the nightly RPP e2e job.
