#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# w8-acceptance.sh — the two-machine acceptance of the collaboration contract
# (docs/specs/cross-machine-collaboration.md §10 row 7, issue #212 W8).
#
# One host runs an RPP adapter from the current build, with OIDC identities
# from the demo IdP `cs-oidc-mock` whose JWKS the adapter pins from disk.
# Two clients (A and B) reach that adapter, B through a forwarded port, and
# drive the pilot routes of one mission. A third identity (C) exists only to
# be refused the third attachment. Every step writes one JSON evidence file;
# evidence holds no bearer, proof, host name or absolute path, and `scan`
# fails if one slips in. Read docs/guides/w8-acceptance.md for the sequence.
#
#   w8-acceptance.sh host-up         <host-dir>
#   w8-acceptance.sh host-token      <host-dir> <A|B|C>
#   w8-acceptance.sh host-snapshot   <host-dir> <label>
#   w8-acceptance.sh host-unchanged  <host-dir> <label>
#   w8-acceptance.sh host-revoke     <host-dir> <A|B|C>
#   w8-acceptance.sh host-down       <host-dir>
#   w8-acceptance.sh client <A|B|C> setup <client-dir> <bundle-dir> <adapter-url>
#   w8-acceptance.sh client <A|B|C> <step> <client-dir>
#       steps: presence third-attach mailbox-send mailbox-receive
#              checkpoint-publish checkpoint-read checkpoint-compare
#              refusal-takeover after-revoke
#   w8-acceptance.sh restore-check   <state-copy-dir>
#   w8-acceptance.sh restore-drill   <state-copy-dir>
#   w8-acceptance.sh relay           <listen-port> <target-port>
#   w8-acceptance.sh scan            <evidence-dir> [<secret-file>...]
#   w8-acceptance.sh local           <work-dir>
#
# Environment (nothing about a machine is hard-coded; all of it is here):
#   W8_BIN_DIR         directory holding cs, cosmon-remote, cosmon-rpp-adapter
#                      and cs-oidc-mock (default: each is looked up on PATH)
#   W8_BIND_HOST       address the IdP, adapter and relay bind (default
#                      127.0.0.1; the IdP's signing key is public, keep it
#                      on loopback)
#   W8_ADAPTER_PORT    adapter port on the host (default 18643)
#   W8_IDP_PORT        demo IdP port on the host (default 18644)
#   W8_RELAY_PORT      `local` only: the port B uses (default 18645)
#   W8_TOKEN_LIFETIME  bearer lifetime in seconds (default 3600)
#   W8_EVIDENCE        evidence directory (default <dir>/evidence)
#   W8_LOCAL_SKIP      `local` only: comma-separated steps to leave out. A
#                      falsification seam: skipping host-revoke must turn
#                      after-revoke red, and the run must exit 1.
#
# Exit codes: 0 every check held; 1 a check failed (the evidence names it);
# 2 usage error or a missing prerequisite.

set -euo pipefail

SELF="$0"
ROLES="A B C"
NOYAU="w8"
AUDIENCE="cosmon-rpp-w8"
SCOPE_READ="cosmon:sessions:read"
SCOPE_WRITE="cosmon:sessions:write"
FORMULA="w8-mission"

die() { echo "w8-acceptance: $*" >&2; exit 2; }
note() { echo "w8-acceptance: $*" >&2; }

# --- tools -------------------------------------------------------------------

bin() {
    local name="$1"
    if [ -n "${W8_BIN_DIR:-}" ]; then
        [ -x "$W8_BIN_DIR/$name" ] || die "$name not found in W8_BIN_DIR"
        printf '%s\n' "$W8_BIN_DIR/$name"
    else
        command -v "$name" >/dev/null 2>&1 || die "$name not found on PATH (or set W8_BIN_DIR)"
        command -v "$name"
    fi
}

need() {
    local tool
    for tool in "$@"; do
        command -v "$tool" >/dev/null 2>&1 || die "missing prerequisite: $tool"
    done
}

sha256_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | cut -d' ' -f1
    else
        shasum -a 256 "$1" | cut -d' ' -f1
    fi
}

sha256_text() {
    if command -v sha256sum >/dev/null 2>&1; then
        printf '%s' "$1" | sha256sum | cut -d' ' -f1
    else
        printf '%s' "$1" | shasum -a 256 | cut -d' ' -f1
    fi
}

abspath() { (cd "$1" && pwd -P); }

role_ok() {
    case "$1" in A | B | C) ;; *) die "role must be A, B or C, not '$1'" ;; esac
}

port_in_use() {
    (exec 3<>"/dev/tcp/$1/$2") 2>/dev/null
}

wait_healthy() {
    local url="$1" what="$2"
    for _ in $(seq 1 100); do
        if curl -fsS --max-time 2 "$url/healthz" >/dev/null 2>&1; then
            return 0
        fi
        sleep 0.2
    done
    die "$what did not answer /healthz"
}

# --- evidence ------------------------------------------------------------------
#
# A step collects checks in $CHECKS (one JSON object per line) and whitelisted
# response projections in $OBSERVED, then `finish_step` writes one file. Only
# values parsed from responses, digests, counts and identifiers the host
# issued are written; never a URL, a path, a bearer or a proof.

STEP_NAME=""
STEP_ROLE=""
STEP_FILE=""
CHECKS=""
OBSERVED=""
FAILED=0

begin_step() {
    STEP_NAME="$1"
    STEP_ROLE="$2"
    STEP_FILE="$3/$4.json"
    mkdir -p "$3"
    CHECKS="$(mktemp)"
    OBSERVED="$(mktemp)"
    FAILED=0
}

# check <name> <expected> <observed>
check() {
    local ok=true
    [ "$2" = "$3" ] || { ok=false; FAILED=1; }
    jq -cn --arg name "$1" --arg expected "$2" --arg observed "$3" --argjson ok "$ok" \
        '{check: $name, expected: $expected, observed: $observed, ok: $ok}' >>"$CHECKS"
    if [ "$ok" = true ]; then
        echo "  ok   $STEP_NAME/$STEP_ROLE: $1"
    else
        echo "  FAIL $STEP_NAME/$STEP_ROLE: $1 (expected '$2', observed '$3')"
    fi
}

# observe <label> <json>
observe() {
    jq -cn --arg label "$1" --argjson value "$2" '{label: $label, value: $value}' >>"$OBSERVED"
}

finish_step() {
    local verdict=pass
    [ "$FAILED" -eq 0 ] || verdict=fail
    jq -n --arg step "$STEP_NAME" --arg role "$STEP_ROLE" --arg verdict "$verdict" \
        --slurpfile checks "$CHECKS" --slurpfile observed "$OBSERVED" \
        '{schema: "cosmon.w8-evidence/v1", step: $step, role: $role, verdict: $verdict,
          checks: $checks, observed: $observed}' >"$STEP_FILE"
    rm -f "$CHECKS" "$OBSERVED"
    echo "$STEP_NAME/$STEP_ROLE: $verdict"
    [ "$verdict" = pass ]
}

# --- host --------------------------------------------------------------------
#
# <host-dir>/
#   home/       HOME for every host-side process (the operator's is untouched)
#   adapter/    adapter state: security/jwks (pinned), nucleons (identities)
#   galaxies/w8 the tenant galaxy; its .cosmon/state holds every canonical
#               record W8 reads back: bindings, presence, mailbox, CAS blobs,
#               evidence admissions, checkpoints
#   handoff/R   the bundle client R needs: client.json, proof, token (0600)
#   run/        pids and host.json
#   logs/       IdP and adapter logs, outside the tenant state on purpose
#   evidence/   host-side evidence

host_env() {
    HOST_DIR="$(abspath "$1")"
    TENANT="$HOST_DIR/galaxies/$NOYAU"
    TENANT_STATE="$TENANT/.cosmon/state"
    HOST_JSON="$HOST_DIR/run/host.json"
    HOST_EVIDENCE="${W8_EVIDENCE:-$HOST_DIR/evidence}"
}

host_cs() {
    (cd "$TENANT" && env -i HOME="$HOST_DIR/home" PATH="$PATH" "$(bin cs)" "$@")
}

mint_token() {
    local role="$1" out="$2" idp_url sub lifetime
    idp_url="$(jq -r .idp_url "$HOST_JSON")"
    sub="$(jq -r --arg r "$role" '.clients[$r].subject' "$HOST_JSON")"
    lifetime="${W8_TOKEN_LIFETIME:-3600}"
    (
        umask 077
        curl -fsS -X POST \
            "$idp_url/issue?sub=$sub&scopes=$SCOPE_READ,$SCOPE_WRITE&lifetime=$lifetime&aud=$AUDIENCE" |
            jq -er .access_token >"$out.tmp"
        mv "$out.tmp" "$out"
    )
}

cmd_host_up() {
    [ $# -eq 1 ] || die "usage: host-up <host-dir>"
    need curl jq
    local dir="$1" bind adapter_port idp_port idp_url adapter_url mission role
    mkdir -p "$dir"
    [ -z "$(ls -A "$dir")" ] || die "host-dir must be empty (refusing to reuse state)"
    host_env "$dir"
    bind="${W8_BIND_HOST:-127.0.0.1}"
    adapter_port="${W8_ADAPTER_PORT:-18643}"
    idp_port="${W8_IDP_PORT:-18644}"
    idp_url="http://$bind:$idp_port"
    adapter_url="http://$bind:$adapter_port"
    port_in_use "$bind" "$adapter_port" && die "adapter port $adapter_port is in use"
    port_in_use "$bind" "$idp_port" && die "IdP port $idp_port is in use"
    mkdir -p "$HOST_DIR/home" "$HOST_DIR/adapter/security/jwks" "$HOST_DIR/adapter/nucleons" \
        "$HOST_DIR/run" "$HOST_DIR/logs" "$TENANT/.cosmon/formulas"
    (umask 077 && mkdir -p "$HOST_DIR/handoff")

    begin_step host-up host "$HOST_EVIDENCE" 00-host-up

    # 1. The demo IdP. It writes the JWKS the adapter pins before it serves.
    # `exec` so that the recorded pid is the server's own, not a subshell's.
    (cd "$HOST_DIR/home" && exec env -i HOME="$HOST_DIR/home" PATH="$PATH" "$(bin cs-oidc-mock)" \
        --bind "$bind:$idp_port" --issuer "$idp_url" --audience "$AUDIENCE" \
        --write-jwks-out "$HOST_DIR/adapter/security/jwks/w8-idp.json") \
        >"$HOST_DIR/logs/idp.log" 2>&1 &
    echo $! >"$HOST_DIR/run/idp.pid"
    wait_healthy "$idp_url" "the demo IdP"

    # 2. The tenant galaxy and its mission. A one-step formula: the mission
    #    is only the pilot surface the clients meet on.
    printf '[project]\nproject_id = "w8-acceptance"\n' >"$TENANT/.cosmon/config.toml"
    cat >"$TENANT/.cosmon/formulas/$FORMULA.formula.toml" <<'FORMULA'
formula = "w8-mission"
description = "Two-machine acceptance mission (W8)"
version = 1

[[steps]]
id = "accept"
title = "Two-machine acceptance"
description = "The mission is the pilot surface the acceptance clients share."
FORMULA
    mission="$(host_cs nucleate "$FORMULA" --json | jq -er .id)"

    # 3. One admitted identity per client machine, same tenant (O2).
    for role in $ROLES; do
        mkdir -p "$HOST_DIR/adapter/nucleons/$NOYAU-$role"
        "$(bin cosmon-rpp-adapter)" nucleon render --noyau "$NOYAU" --sub "w8-client-$role" \
            --iss "$idp_url" --aud "$AUDIENCE" --nucleon-id "$NOYAU-$role" \
            --scope "$SCOPE_READ" --scope "$SCOPE_WRITE" \
            >"$HOST_DIR/adapter/nucleons/$NOYAU-$role/oidc-identity.toml"
    done

    # 4. The adapter, from this build, against that state.
    printf 'state_dir = "%s"\ngalaxies_root = "%s"\n' \
        "$HOST_DIR/adapter" "$HOST_DIR/galaxies" >"$HOST_DIR/run/rpp.toml"
    (cd "$HOST_DIR/home" && exec env -i HOME="$HOST_DIR/home" PATH="$PATH" \
        "$(bin cosmon-rpp-adapter)" --config "$HOST_DIR/run/rpp.toml" \
        --bind "$bind:$adapter_port") >"$HOST_DIR/logs/adapter.log" 2>&1 &
    echo $! >"$HOST_DIR/run/adapter.pid"
    wait_healthy "$adapter_url" "the adapter"
    observe adapter "$(curl -fsS "$adapter_url/healthz" | jq -c '{service, version, api_surface_version}')"

    # 5. One collaboration binding per client, sessions scopes only. The
    #    proof is written once, 0600, into that client's bundle.
    jq -n --arg mission "$mission" --arg idp "$idp_url" --arg adapter "$adapter_url" \
        --arg bind "$bind" --arg ap "$adapter_port" --arg ip "$idp_port" \
        '{mission: $mission, idp_url: $idp, adapter_url: $adapter, bind: $bind,
          adapter_port: $ap, idp_port: $ip, clients: {}}' >"$HOST_JSON"
    for role in $ROLES; do
        local bundle="$HOST_DIR/handoff/$role" binding
        (umask 077 && mkdir -p "$bundle")
        binding="$(host_cs collaboration bind --json --issuer "$idp_url" \
            --subject "w8-client-$role" --audience "$AUDIENCE" --tenant "$NOYAU" \
            --mission "$mission" --scope "$SCOPE_READ" --scope "$SCOPE_WRITE" \
            --label "machine-$role" --proof-out "$bundle/proof")"
        jq -n --arg role "$role" --arg mission "$mission" --arg issuer "$idp_url" \
            --arg audience "$AUDIENCE" --arg noyau "$NOYAU" --argjson b "$binding" \
            '{role: $role, mission: $mission, noyau: $noyau, issuer: $issuer,
              audience: $audience, subject: $b.subject, attachment: $b.attachment,
              binding: $b.id}' >"$bundle/client.json"
        jq --arg r "$role" --slurpfile c "$bundle/client.json" '.clients[$r] = $c[0]' \
            "$HOST_JSON" >"$HOST_JSON.tmp" && mv "$HOST_JSON.tmp" "$HOST_JSON"
        mint_token "$role" "$bundle/token"
        check "binding $role active" true "$(jq -r .active <<<"$binding")"
        check "binding $role is a pilot binding of the mission" "pilot_mission $mission" \
            "$(jq -r '"\(.capability.kind) \(.capability.mission)"' <<<"$binding")"
        check "binding $role scopes" "$SCOPE_READ,$SCOPE_WRITE" "$(jq -r '.scopes | sort | join(",")' <<<"$binding")"
        check "proof $role mode" 600 "$(stat -c %a "$bundle/proof" 2>/dev/null || stat -f %Lp "$bundle/proof")"
        observe "binding $role" "$(jq -c '{id, attachment, label, revision, scopes}' <<<"$binding")"
    done
    observe mission "$(jq -cn --arg m "$mission" '{mission: $m}')"
    finish_step || return 1
    echo "host is up. Hand each client its bundle out of band: $HOST_DIR/handoff/<A|B|C>"
}

cmd_host_token() {
    [ $# -eq 2 ] || die "usage: host-token <host-dir> <A|B|C>"
    role_ok "$2"
    host_env "$1"
    mint_token "$2" "$HOST_DIR/handoff/$2/token"
    echo "new bearer for $2 in $HOST_DIR/handoff/$2/token; copy it to the client's <client-dir>/token"
}

# Digest of every file and directory name under the tenant state: equal
# digests mean the canonical records did not change.
state_digest() {
    (cd "$TENANT_STATE" && {
        find . -type f -print | LC_ALL=C sort | while IFS= read -r f; do
            printf '%s %s\n' "$(sha256_file "$f")" "$f"
        done
        find . -type d -print | LC_ALL=C sort
    }) | { if command -v sha256sum >/dev/null 2>&1; then sha256sum; else shasum -a 256; fi; } | cut -d' ' -f1
}

cmd_host_snapshot() {
    [ $# -eq 2 ] || die "usage: host-snapshot <host-dir> <label>"
    host_env "$1"
    state_digest >"$HOST_DIR/run/snapshot-$2"
    echo "snapshot '$2' recorded"
}

cmd_host_unchanged() {
    [ $# -eq 2 ] || die "usage: host-unchanged <host-dir> <label>"
    host_env "$1"
    [ -f "$HOST_DIR/run/snapshot-$2" ] || die "no snapshot '$2'"
    begin_step "unchanged-$2" host "$HOST_EVIDENCE" "12-host-unchanged-$2"
    check "tenant state digest equals the snapshot '$2'" "$(cat "$HOST_DIR/run/snapshot-$2")" "$(state_digest)"
    finish_step
}

cmd_host_revoke() {
    [ $# -eq 2 ] || die "usage: host-revoke <host-dir> <A|B|C>"
    role_ok "$2"
    host_env "$1"
    local id out
    id="$(jq -r --arg r "$2" '.clients[$r].binding' "$HOST_JSON")"
    begin_step revoke host "$HOST_EVIDENCE" "10-host-revoke-$2"
    out="$(host_cs collaboration revoke "$id" --json)"
    check "binding $2 no longer active" false "$(jq -r .active <<<"$out")"
    check "binding $2 revision advanced" 2 "$(jq -r .revision <<<"$out")"
    observe "revoked $2" "$(jq -c '{id, attachment, active, revision, revoked_at}' <<<"$out")"
    state_digest >"$HOST_DIR/run/snapshot-after-revoke-$2"
    finish_step
}

cmd_host_down() {
    [ $# -eq 1 ] || die "usage: host-down <host-dir>"
    host_env "$1"
    local p port
    for p in adapter idp; do
        if [ -f "$HOST_DIR/run/$p.pid" ]; then
            kill "$(cat "$HOST_DIR/run/$p.pid")" 2>/dev/null || true
            rm -f "$HOST_DIR/run/$p.pid"
        fi
    done
    [ -f "$HOST_JSON" ] || { echo "host stopped"; return 0; }
    for port in "$(jq -r .adapter_port "$HOST_JSON")" "$(jq -r .idp_port "$HOST_JSON")"; do
        for _ in $(seq 1 50); do
            port_in_use "$(jq -r .bind "$HOST_JSON")" "$port" || break
            sleep 0.1
        done
        if port_in_use "$(jq -r .bind "$HOST_JSON")" "$port"; then
            note "port $port still answers after host-down; stop that process by hand"
            return 1
        fi
    done
    echo "host stopped; the tenant state stays at $TENANT_STATE for the restore check"
}

# --- clients ----------------------------------------------------------------
#
# <client-dir>/
#   home/        HOME of this client's cosmon-remote: profile and the file
#                credential store that holds the attachment proof
#   client.json  the non-secret half of the bundle
#   token        the bearer (0600); passed with --token, because the env
#                bearer selects a credential backend that holds no proof
#   work/        scratch files
#   evidence/    this client's evidence

client_env() {
    CLIENT_DIR="$(abspath "$1")"
    CLIENT_JSON="$CLIENT_DIR/client.json"
    CLIENT_EVIDENCE="${W8_EVIDENCE:-$CLIENT_DIR/evidence}"
    [ -f "$CLIENT_JSON" ] || [ "${2:-}" = setup ] || die "no client.json; run 'client <role> setup' first"
    if [ -f "$CLIENT_JSON" ]; then
        MISSION="$(jq -r .mission "$CLIENT_JSON")"
        SELF_ATT="$(jq -r .attachment "$CLIENT_JSON")"
    fi
}

remote_raw() {
    env -i HOME="$CLIENT_DIR/home" PATH="$PATH" COSMON_REMOTE_CRED_BACKEND=file \
        "$(bin cosmon-remote)" --profile w8 "$@"
}

# call <outfile> <args...>: one authenticated call; prints the exit code.
call() {
    local out="$1" rc=0
    shift
    remote_raw --json --token "$(cat "$CLIENT_DIR/token")" "$@" >"$out" 2>"$out.stderr" || rc=$?
    echo "$rc"
}

# The `error` field of a refusal, or "none" for an accepted call.
code_of() { jq -r '.error // "none"' "$1" 2>/dev/null || echo "unparsable"; }

cmd_client_setup() {
    local role="$1" dir="$2" bundle="$3" url="$4" kv
    [ -f "$bundle/client.json" ] && [ -f "$bundle/proof" ] && [ -f "$bundle/token" ] ||
        die "bundle must hold client.json, proof and token"
    [ "$(jq -r .role "$bundle/client.json")" = "$role" ] || die "bundle is not role $role's"
    mkdir -p "$dir"
    client_env "$dir" setup
    (umask 077 && mkdir -p "$CLIENT_DIR/home" "$CLIENT_DIR/work")
    cp "$bundle/client.json" "$CLIENT_JSON"
    printf '%s\n' "$url" >"$CLIENT_DIR/adapter_url"
    (umask 077 && cp "$bundle/token" "$CLIENT_DIR/token")
    client_env "$dir"
    local c="$CLIENT_JSON"
    begin_step setup "$role" "$CLIENT_EVIDENCE" "01-setup-$role"
    remote_raw config init w8 "$url" >/dev/null
    for kv in "issuer $(jq -r .issuer "$c")" "oidc-url $(jq -r .issuer "$c")" \
        "client-id $(jq -r .audience "$c")" "aud $(jq -r .audience "$c")" \
        "sub $(jq -r .subject "$c")" "noyau $(jq -r .noyau "$c")" \
        "attachment $(jq -r .attachment "$c")" "phone-home off"; do
        # shellcheck disable=SC2086 # two words: key and value
        remote_raw config set $kv >/dev/null
    done
    local stored
    stored="$(remote_raw --json work store-proof <"$bundle/proof" | jq -r .stored)"
    check "proof imported into the client credential store" true "$stored"
    # The proof now lives only in the credential store (spec §2).
    rm -f "$bundle/proof"
    check "transferred proof file removed" absent "$([ -e "$bundle/proof" ] && echo present || echo absent)"
    observe client "$(jq -c '{role, mission, attachment, subject}' "$c")"
    finish_step
}

step_presence() {
    local role="$1" w="$CLIENT_DIR/work" rc wait
    begin_step presence "$role" "$CLIENT_EVIDENCE" "02-presence-$role"
    rc="$(call "$w/attach" pilot attach "$MISSION" --key "w8-attach-$role" --label "machine-$role")"
    check "attach accepted" "0 none" "$rc $(code_of "$w/attach")"
    check "attach is a first admission" false "$(jq -r .duplicate "$w/attach")"
    check "attachment is this client's" "$SELF_ATT" "$(jq -r .attachment.attachment "$w/attach")"
    observe attach "$(jq -c '{duplicate, attachment: .attachment.attachment, self: .attachment.self}' "$w/attach")"
    rc="$(call "$w/attach2" pilot attach "$MISSION" --key "w8-attach-$role" --label "machine-$role")"
    check "attach retried with the same key is a duplicate" "0 true" "$rc $(jq -r .duplicate "$w/attach2")"

    # Attach records a heartbeat, so an immediate one is refused (one per
    # 10 s); wait out the Retry-After and the next one is accepted.
    rc="$(call "$w/beat1" pilot heartbeat "$MISSION")"
    check "heartbeat right after attach is rate-limited" heartbeat_too_soon "$(code_of "$w/beat1")"
    wait="$(jq -r '.retry_after_seconds // 10' "$w/beat1" 2>/dev/null || echo 10)"
    sleep "$((wait + 1))"
    rc="$(call "$w/beat2" pilot heartbeat "$MISSION")"
    check "heartbeat after the interval accepted" "0 none" "$rc $(code_of "$w/beat2")"
    observe heartbeat "$(jq -c '{error, retry_after_seconds}' "$w/beat1")"

    rc="$(call "$w/peers" pilot peers "$MISSION")"
    check "peers listed" "0 none" "$rc $(code_of "$w/peers")"
    check "peers include this attachment as self" true \
        "$(jq -r --arg a "$SELF_ATT" '[.attachments[] | select(.attachment == $a and .self)] | length == 1' "$w/peers")"
    check "this attachment's heartbeat advanced past its attach time" true \
        "$(jq -r --arg a "$SELF_ATT" '.attachments[] | select(.attachment == $a) | .heartbeat_at > .attached_at' "$w/peers")"
    if [ "$role" = B ]; then
        check "the second client sees two attachments" 2 "$(jq -r '.attachments | length' "$w/peers")"
    fi
    observe peers "$(jq -c '{count: (.attachments | length), attachments: [.attachments[] | {attachment, self}]}' "$w/peers")"
    finish_step
}

step_third_attach() {
    local role="$1" w="$CLIENT_DIR/work" rc
    begin_step third-attach "$role" "$CLIENT_EVIDENCE" "03-third-attach-$role"
    rc="$(call "$w/attach" pilot attach "$MISSION" --key "w8-attach-$role")"
    check "third attach refused" attachment_limit "$(code_of "$w/attach")"
    check "client exits non-zero on the refusal" true "$([ "$rc" -ne 0 ] && echo true || echo false)"
    rc="$(call "$w/peers" pilot peers "$MISSION")"
    check "peers still lists exactly two attachments" "0 2" "$rc $(jq -r '.attachments | length' "$w/peers")"
    check "the refused attachment is not among them" 0 \
        "$(jq -r --arg a "$SELF_ATT" '[.attachments[] | select(.attachment == $a)] | length' "$w/peers")"
    observe refusal "$(jq -c '{error}' "$w/attach")"
    finish_step
}

mailbox_text() { printf 'W8 mailbox message for mission %s, from A to B.' "$MISSION"; }

# The one other attachment on the mission, from this client's point of view.
other_attachment() {
    jq -r --arg a "$SELF_ATT" '[.attachments[] | select(.attachment != $a)] | if length == 1 then .[0].attachment else "ambiguous" end' "$1"
}

step_mailbox_send() {
    local role="$1" w="$CLIENT_DIR/work" rc to text
    begin_step mailbox-send "$role" "$CLIENT_EVIDENCE" "04-mailbox-send-$role"
    call "$w/peers" pilot peers "$MISSION" >/dev/null
    to="$(other_attachment "$w/peers" 2>/dev/null || echo ambiguous)"
    check "exactly one other attachment to write to" true "$([ "$to" != ambiguous ] && echo true || echo false)"
    text="$(mailbox_text)"
    rc="$(call "$w/send1" pilot send "$MISSION" --to "$to" --key w8-msg-1 --message "$text")"
    check "send accepted" "0 none" "$rc $(code_of "$w/send1")"
    check "send is a first admission" false "$(jq -r .duplicate "$w/send1")"
    check "payload hash is the SHA-256 of the text" "$(sha256_text "$text")" "$(jq -r .message.payload_hash "$w/send1")"
    rc="$(call "$w/send2" pilot send "$MISSION" --to "$to" --key w8-msg-1 --message "$text")"
    check "replay with the same key and body is a duplicate" "0 true" "$rc $(jq -r .duplicate "$w/send2")"
    check "replay returns the same message" "$(jq -r .message.id "$w/send1")" "$(jq -r .message.id "$w/send2")"
    rc="$(call "$w/send3" pilot send "$MISSION" --to "$to" --key w8-msg-1 --message "$text (changed)")"
    check "same key with a different body refused" key_collision "$(code_of "$w/send3")"
    observe send "$(jq -c '{duplicate, id: .message.id, from: .message.from, to: .message.to, payload_hash: .message.payload_hash}' "$w/send1")"
    observe collision "$(jq -c '{error}' "$w/send3")"
    finish_step
}

step_mailbox_receive() {
    local role="$1" w="$CLIENT_DIR/work" rc from id
    begin_step mailbox-receive "$role" "$CLIENT_EVIDENCE" "05-mailbox-receive-$role"
    call "$w/peers" pilot peers "$MISSION" >/dev/null
    from="$(other_attachment "$w/peers" 2>/dev/null || echo ambiguous)"
    rc="$(call "$w/inbox1" pilot inbox "$MISSION")"
    check "inbox read" "0 none" "$rc $(code_of "$w/inbox1")"
    # One admission: the replay above left one message, not two.
    check "exactly one message from the sender" 1 \
        "$(jq -r --arg f "$from" '[.messages[] | select(.from == $f)] | length' "$w/inbox1")"
    check "its body is the text sent" "$(mailbox_text)" \
        "$(jq -r --arg f "$from" '.messages[] | select(.from == $f) | .body' "$w/inbox1")"
    check "its hash is the SHA-256 of that body" "$(sha256_text "$(mailbox_text)")" \
        "$(jq -r --arg f "$from" '.messages[] | select(.from == $f) | .payload_hash' "$w/inbox1")"
    id="$(jq -r --arg f "$from" '[.messages[] | select(.from == $f)][0].id' "$w/inbox1" 2>/dev/null || echo none)"
    rc="$(call "$w/ack1" pilot ack "$MISSION" "$id")"
    check "ack accepted" "0 false" "$rc $(jq -r .duplicate "$w/ack1")"
    rc="$(call "$w/ack2" pilot ack "$MISSION" "$id")"
    check "second ack is a duplicate" "0 true" "$rc $(jq -r .duplicate "$w/ack2")"
    rc="$(call "$w/inbox2" pilot inbox "$MISSION")"
    check "inbox empty after the ack" "0 0" "$rc $(jq -r '.messages | length' "$w/inbox2")"
    observe inbox "$(jq -c '{messages: [.messages[] | {id, from, to, sequence, payload_hash, state}]}' "$w/inbox1")"
    finish_step
}

checkpoint_json() {
    # checkpoint_json <id> <sha256> <size>
    jq -n --arg id "$1" --arg d "$2" --argjson s "$3" \
        '{schema: "cosmon.checkpoint/v2", id: $id, lease_epoch: 1, evidence_refs: [{sha256: $d, size: $s}]}'
}

# The checks every comparison read must pass, from either side.
compare_checks() {
    local rc="$1" f="$2"
    check "comparison read" "0 none" "$rc $(code_of "$f")"
    check "both sides complete" "complete complete" "$(jq -r '"\(.revision.completeness) \(.against.completeness)"' "$f" 2>/dev/null || echo unparsable)"
    check "no unresolved evidence in the comparison" 0 \
        "$(jq -r '[.drift.findings[] | select(.class == "unresolved_evidence")] | length' "$f" 2>/dev/null || echo unparsable)"
    observe compare "$(jq -c '{revision, against, verdict: .drift.verdict, classes: [.drift.findings[].class]}' "$f" 2>/dev/null || echo '{"unparsable": true}')"
}

step_checkpoint_publish() {
    local role="$1" w="$CLIENT_DIR/work" rc file digest size
    begin_step checkpoint-publish "$role" "$CLIENT_EVIDENCE" "06-checkpoint-publish-$role"
    file="$w/evidence-$role.txt"
    rm -f "$file"
    printf 'W8 evidence for mission %s, nonce %s\n' "$MISSION" \
        "$(od -An -N8 -tx1 /dev/urandom | tr -d ' \n')" >"$file"
    digest="$(sha256_file "$file")"
    size="$(wc -c <"$file" | tr -d ' ')"
    rc="$(call "$w/put" pilot evidence put "$MISSION" "$file")"
    check "evidence upload accepted" "0 none" "$rc $(code_of "$w/put")"
    check "host digest equals the local digest" "$digest $size" "$(jq -r '"\(.evidence.sha256) \(.evidence.size)"' "$w/put")"
    checkpoint_json "w8-$role" "$digest" "$size" >"$w/checkpoint-$role.json"
    rc="$(call "$w/publish1" pilot checkpoint publish "$MISSION" --file "$w/checkpoint-$role.json")"
    check "checkpoint published" "0 false" "$rc $(jq -r .duplicate "$w/publish1")"
    rc="$(call "$w/publish2" pilot checkpoint publish "$MISSION" --file "$w/checkpoint-$role.json")"
    check "identical republish is a duplicate" "0 true" "$rc $(jq -r .duplicate "$w/publish2")"
    observe evidence "$(jq -c '.evidence' "$w/put")"
    observe checkpoint "$(jq -c '.checkpoint | {id, schema, session_id}' "$w/publish1")"
    finish_step
}

step_checkpoint_read() {
    local role="$1" w="$CLIENT_DIR/work" rc digest size got
    begin_step checkpoint-read "$role" "$CLIENT_EVIDENCE" "07-checkpoint-read-$role"
    rc="$(call "$w/show" pilot checkpoint show "$MISSION" w8-A)"
    check "the other client's checkpoint is readable here" "0 none" "$rc $(code_of "$w/show")"
    check "it is complete" complete "$(jq -r .completeness "$w/show")"
    check "every cited reference is readable" true \
        "$(jq -r '(.evidence | length) > 0 and all(.evidence[]; .status == "readable")' "$w/show")"
    digest="$(jq -r '.evidence[0].sha256' "$w/show" 2>/dev/null || echo none)"
    size="$(jq -r '.evidence[0].size' "$w/show" 2>/dev/null || echo none)"
    got="$w/evidence-from-A.bin"
    rm -f "$got"
    rc="$(call "$w/get" pilot evidence get "$MISSION" "$digest" --out "$got")"
    check "evidence downloaded" "0 none" "$rc $(code_of "$w/get")"
    # B never had A's file: the witness is the digest the host cited.
    check "downloaded bytes hash to the cited digest" "$digest" "$([ -f "$got" ] && sha256_file "$got" || echo none)"
    check "downloaded size is the cited size" "$size" "$([ -f "$got" ] && wc -c <"$got" | tr -d ' ' || echo none)"
    checkpoint_json "w8-$role" "$digest" "$size" >"$w/checkpoint-$role.json"
    rc="$(call "$w/publish" pilot checkpoint publish "$MISSION" --file "$w/checkpoint-$role.json")"
    check "this client publishes its own checkpoint citing the same evidence" "0 none" "$rc $(code_of "$w/publish")"
    rc="$(call "$w/compare" pilot checkpoint compare "$MISSION" "w8-$role" --against w8-A)"
    compare_checks "$rc" "$w/compare"
    observe show "$(jq -c '{completeness, evidence, checkpoint: (.checkpoint | {id, schema, session_id, mission_id})}' "$w/show")"
    finish_step
}

step_checkpoint_compare() {
    local role="$1" w="$CLIENT_DIR/work" rc
    begin_step checkpoint-compare "$role" "$CLIENT_EVIDENCE" "08-checkpoint-compare-$role"
    rc="$(call "$w/compare" pilot checkpoint compare "$MISSION" "w8-$role" --against w8-B)"
    compare_checks "$rc" "$w/compare"
    finish_step
}

# Raw HTTP, for the routes cosmon-remote has no verb for. Bearer and proof
# go in a 0600 header file read by curl (-H @file), never in argv.
raw_http() {
    # raw_http <method> <path> <body-out> [<json-body>]; prints the status
    local method="$1" path="$2" out="$3" body="${4:-}" hf url f
    url="$(cat "$CLIENT_DIR/adapter_url")"
    hf="$CLIENT_DIR/work/headers"
    # The proof is read back from this client's file credential store (the
    # backend `remote_raw` forces), from the record of this attachment.
    (umask 077 && {
        printf 'Authorization: Bearer %s\n' "$(cat "$CLIENT_DIR/token")"
        printf 'cosmon-attachment: %s\n' "$SELF_ATT"
        find "$CLIENT_DIR/home" -type f -name '*.proof' | while IFS= read -r f; do
            jq -r --arg a "$SELF_ATT" 'select(.attachment == $a) | "cosmon-attachment-proof: \(.proof)"' "$f"
        done
    } >"$hf")
    if [ -n "$body" ]; then
        curl -sS -o "$out" -w '%{http_code}' -H "@$hf" -H 'content-type: application/json' \
            -X "$method" --data "$body" "$url$path"
    else
        curl -sS -o "$out" -w '%{http_code}' -H "@$hf" -X "$method" "$url$path"
    fi
    rm -f "$hf"
}

step_refusal_takeover() {
    local role="$1" w="$CLIENT_DIR/work" status
    begin_step refusal-takeover "$role" "$CLIENT_EVIDENCE" "09-refusal-takeover-$role"
    # Control: the same headers reach a mounted route.
    status="$(raw_http GET "/v1/pilot/$MISSION/attachments" "$w/control")"
    check "control call with the same credentials" 200 "$status"
    status="$(raw_http POST "/v1/pilot/$MISSION/takeover-requests" "$w/tk-post" '{"idempotency_key":"w8-takeover"}')"
    check "takeover request is unmounted (X-TAKEOVER)" 404 "$status"
    check "takeover request discloses no body" 0 "$(wc -c <"$w/tk-post" | tr -d ' ')"
    status="$(raw_http GET "/v1/pilot/$MISSION/takeover-requests/w8-takeover" "$w/tk-get")"
    check "takeover show is unmounted (X-TAKEOVER)" 404 "$status"
    check "takeover show discloses no body" 0 "$(wc -c <"$w/tk-get" | tr -d ' ')"
    finish_step
}

step_after_revoke() {
    local role="$1" w="$CLIENT_DIR/work" rc to
    begin_step after-revoke "$role" "$CLIENT_EVIDENCE" "11-after-revoke-$role"
    to="$(jq -r .attachment "$CLIENT_JSON")"
    # A write first: the refusal must come before anything is written.
    rc="$(call "$w/send" pilot send "$MISSION" --to "$to" --key w8-after-revoke --message "written after revocation")"
    check "send after revocation refused" binding_revoked "$(code_of "$w/send")"
    check "client exits non-zero" true "$([ "$rc" -ne 0 ] && echo true || echo false)"
    rc="$(call "$w/beat" pilot heartbeat "$MISSION")"
    check "heartbeat after revocation refused" binding_revoked "$(code_of "$w/beat")"
    rc="$(call "$w/peers" pilot peers "$MISSION")"
    check "peers after revocation refused" binding_revoked "$(code_of "$w/peers")"
    observe refusal "$(jq -c '{error}' "$w/send")"
    finish_step
}

cmd_client() {
    [ $# -ge 3 ] || die "usage: client <A|B|C> <step> <client-dir> [...]"
    local role="$1" step="$2" dir="$3"
    role_ok "$role"
    need curl jq
    shift 3
    if [ "$step" = setup ]; then
        [ $# -eq 2 ] || die "usage: client <role> setup <client-dir> <bundle-dir> <adapter-url>"
        cmd_client_setup "$role" "$dir" "$1" "$2"
        return
    fi
    [ $# -eq 0 ] || die "unexpected arguments after the client dir"
    client_env "$dir"
    case "$step" in
        presence) step_presence "$role" ;;
        third-attach) step_third_attach "$role" ;;
        mailbox-send) step_mailbox_send "$role" ;;
        mailbox-receive) step_mailbox_receive "$role" ;;
        checkpoint-publish) step_checkpoint_publish "$role" ;;
        checkpoint-read) step_checkpoint_read "$role" ;;
        checkpoint-compare) step_checkpoint_compare "$role" ;;
        refusal-takeover) step_refusal_takeover "$role" ;;
        after-revoke) step_after_revoke "$role" ;;
        *) die "unknown client step: $step" ;;
    esac
}

# --- restore ----------------------------------------------------------------

# verify_json <state-dir> <out>: run the host instrument from a neutral cwd
# and a clean environment; prints its exit code.
verify_json() {
    local state="$1" out="$2" rc=0 home
    home="$(mktemp -d)"
    (cd / && env -i HOME="$home" PATH="$PATH" "$(bin cs)" sessions checkpoint verify \
        --config "$state" --json) >"$out" 2>"$out.stderr" || rc=$?
    rm -rf "$home"
    echo "$rc"
}

restore_prereq() {
    need jq
    [ -d "$1" ] || die "no such state directory"
    "$(bin cs)" sessions checkpoint verify --help >/dev/null 2>&1 ||
        die "this cs has no 'sessions checkpoint verify'; install cs from a build that has it"
}

cmd_restore_check() {
    [ $# -eq 1 ] || die "usage: restore-check <state-copy-dir>"
    restore_prereq "$1"
    local state out rc evidence
    state="$(abspath "$1")"
    evidence="${W8_EVIDENCE:-$(pwd -P)/evidence}"
    out="$(mktemp)"
    begin_step restore-check host "$evidence" 13-restore-check
    rc="$(verify_json "$state" "$out")"
    # Exit 2 means an empty store: not a success.
    check "verify exits 0" 0 "$rc"
    check "verify outcome" verified "$(jq -r .outcome "$out" 2>/dev/null || echo unparsable)"
    check "at least one checkpoint verified" true "$(jq -r '(.checkpoints | length) > 0' "$out" 2>/dev/null || echo false)"
    check "every reference readable" true \
        "$(jq -r '[.checkpoints[].evidence[]] | (length > 0) and all(.status == "readable")' "$out" 2>/dev/null || echo false)"
    # Names each reference that is not readable, so a failure says which blob.
    check "references not readable" none \
        "$(jq -r '[.checkpoints[] | .mission as $m | .id as $c | .evidence[] | select(.status != "readable")
                   | "\($m)/\($c):\(.sha256):\(.status)"] | if length == 0 then "none" else join(",") end' "$out" 2>/dev/null || echo unparsable)"
    observe verify "$(jq -c . "$out" 2>/dev/null || echo '{"unparsable": true}')"
    rm -f "$out" "$out.stderr"
    finish_step
}

cmd_restore_drill() {
    [ $# -eq 1 ] || die "usage: restore-drill <state-copy-dir>"
    restore_prereq "$1"
    local src scratch copy out rc digest evidence citing
    src="$(abspath "$1")"
    evidence="${W8_EVIDENCE:-$(pwd -P)/evidence}"
    # Never damage the directory given: work on a second, throwaway copy.
    scratch="$(mktemp -d)"
    copy="$scratch/state"
    cp -Rp "$src" "$copy"
    out="$scratch/verify.json"
    begin_step restore-drill host "$evidence" 14-restore-drill
    rc="$(verify_json "$copy" "$out")"
    check "intact copy verifies" 0 "$rc"
    digest="$(jq -r '[.checkpoints[].evidence[].sha256][0] // "none"' "$out" 2>/dev/null || echo none)"
    check "a cited blob exists in the copy" true \
        "$([ -f "$copy/cas/${digest:0:2}/$digest" ] && echo true || echo false)"
    rm -f "$copy/cas/${digest:0:2}/$digest"
    rc="$(verify_json "$copy" "$out")"
    check "verify fails once the blob is gone" 1 "$rc"
    check "outcome" incomplete "$(jq -r .outcome "$out")"
    check "the deleted blob is named missing" missing \
        "$(jq -r --arg d "$digest" '[.checkpoints[].evidence[] | select(.sha256 == $d) | .status] | unique | join(",")' "$out")"
    citing="$(jq -r --arg d "$digest" '[.checkpoints[] | select(any(.evidence[]; .sha256 == $d)) | "\(.mission)/\(.id)"] | sort | join(",")' "$out" 2>/dev/null || echo none)"
    check "failing lists every checkpoint citing it" "$citing" "$(jq -r '.failing | sort | join(",")' "$out" 2>/dev/null || echo none)"
    local named=true entry
    for entry in $(tr ',' ' ' <<<"$citing"); do
        grep -qF "$entry" "$out.stderr" || named=false
    done
    check "stderr names every failing checkpoint" true "$named"
    observe "removed blob" "$(jq -cn --arg d "$digest" '{sha256: $d}')"
    observe verify "$(jq -c . "$out")"
    rm -rf "$scratch"
    finish_step
}

# --- relay ------------------------------------------------------------------
#
# A stand-in for `ssh -R <port>:<adapter>` when both clients run on the host:
# B dials this port and never the adapter's. Plain TCP, loopback only.

cmd_relay() {
    [ $# -eq 2 ] || die "usage: relay <listen-port> <target-port>"
    need python3
    exec python3 -I -c '
import socket, sys, threading
host, lp, tp = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
def pipe(a, b):
    try:
        while True:
            d = a.recv(65536)
            if not d:
                break
            b.sendall(d)
    except OSError:
        pass
    finally:
        for s in (a, b):
            try:
                s.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
srv = socket.socket()
srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
srv.bind((host, lp))
srv.listen(16)
n = 0
while True:
    c, _ = srv.accept()
    n += 1
    print("relay: connection %d" % n, flush=True)
    try:
        u = socket.create_connection((host, tp))
    except OSError:
        c.close()
        continue
    threading.Thread(target=pipe, args=(c, u), daemon=True).start()
    threading.Thread(target=pipe, args=(u, c), daemon=True).start()
' "${W8_BIND_HOST:-127.0.0.1}" "$1" "$2"
}

# --- scan -------------------------------------------------------------------
#
# Fails if any evidence file holds a secret value (each line of each secret
# file), a JWT- or proof-shaped value, this machine's host name, $HOME, an
# absolute path or a URL.

cmd_scan() {
    [ $# -ge 1 ] || die "usage: scan <evidence-dir> [<secret-file>...]"
    local dir="$1" found=0 f secret name
    shift
    [ -d "$dir" ] || die "no such evidence directory"
    local patterns
    patterns="$(mktemp)"
    for f in "$@"; do
        while IFS= read -r secret || [ -n "$secret" ]; do
            [ -n "$secret" ] && printf '%s\n' "$secret" >>"$patterns"
        done <"$f"
    done
    if [ -n "${HOME:-}" ] && [ "$HOME" != / ]; then printf '%s\n' "$HOME" >>"$patterns"; fi
    if [ -s "$patterns" ] && grep -rlF -f "$patterns" "$dir" >/dev/null 2>&1; then
        echo "scan: a secret or \$HOME appears in: $(grep -rlF -f "$patterns" "$dir" | sed "s|^$dir/||" | tr '\n' ' ')"
        found=1
    fi
    # Host names as whole words: a short name such as "mac" must not match
    # inside "machine-A".
    : >"$patterns"
    for name in "$(hostname 2>/dev/null || true)" "$(hostname -s 2>/dev/null || true)"; do
        if [ -n "$name" ]; then printf '%s\n' "$name" >>"$patterns"; fi
    done
    if [ -s "$patterns" ] && grep -rlwF -f "$patterns" "$dir" >/dev/null 2>&1; then
        echo "scan: this machine's host name appears in: $(grep -rlwF -f "$patterns" "$dir" | sed "s|^$dir/||" | tr '\n' ' ')"
        found=1
    fi
    rm -f "$patterns"
    # An absolute path: a slash-led path segment after a quote, space or '='.
    if grep -rlE '(^|["[:space:]=])/(Users|home|private|tmp|var|etc|opt|root|Volumes|mnt|srv|nix)(/|")' "$dir" >/dev/null 2>&1; then
        echo "scan: an absolute path appears in: $(grep -rlE '(^|["[:space:]=])/(Users|home|private|tmp|var|etc|opt|root|Volumes|mnt|srv|nix)(/|")' "$dir" | sed "s|^$dir/||" | tr '\n' ' ')"
        found=1
    fi
    # Shapes, for values no secret file names (a proof deleted after import,
    # a bearer re-minted since): a JWT, and an attachment proof.
    if grep -rlE 'eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+' "$dir" >/dev/null 2>&1; then
        echo "scan: a JWT-shaped value appears in: $(grep -rlE 'eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+' "$dir" | sed "s|^$dir/||" | tr '\n' ' ')"
        found=1
    fi
    if grep -rlE 'cap1-[0-9a-fA-F]{64}' "$dir" >/dev/null 2>&1; then
        echo "scan: an attachment-proof-shaped value appears in: $(grep -rlE 'cap1-[0-9a-fA-F]{64}' "$dir" | sed "s|^$dir/||" | tr '\n' ' ')"
        found=1
    fi
    if grep -rlE 'https?://' "$dir" >/dev/null 2>&1; then
        echo "scan: a URL appears in: $(grep -rlE 'https?://' "$dir" | sed "s|^$dir/||" | tr '\n' ' ')"
        found=1
    fi
    if [ "$found" -eq 0 ]; then
        echo "scan: clean ($(find "$dir" -type f | wc -l | tr -d ' ') files)"
        return 0
    fi
    return 1
}

# --- local ------------------------------------------------------------------
#
# The whole acceptance on one machine: host, A and C dial the adapter
# directly, B dials it through the relay. This is what the operator's
# two-machine run is checked against, and what the nightly e2e lane runs.

relay_count() { grep -c '^relay: connection' "$1" 2>/dev/null || true; }

cleanup_local() {
    if [ -n "${L_RELAY_PID:-}" ]; then kill "$L_RELAY_PID" 2>/dev/null || true; fi
    if [ -n "${L_HOST:-}" ]; then "$SELF" host-down "$L_HOST" >/dev/null 2>&1 || true; fi
    if [ -n "${L_SECRETS:-}" ]; then rm -f "$L_SECRETS"; fi
}

skipped() {
    case ",${W8_LOCAL_SKIP:-}," in *",$1,"*) return 0 ;; *) return 1 ;; esac
}

cmd_local() {
    [ $# -eq 1 ] || die "usage: local <work-dir>"
    need curl jq python3
    local work host bind adapter_port relay_port url_direct url_relay evidence rc=0 role
    mkdir -p "$1"
    [ -z "$(ls -A "$1")" ] || die "work-dir must be empty"
    work="$(abspath "$1")"
    host="$work/host"
    bind="${W8_BIND_HOST:-127.0.0.1}"
    adapter_port="${W8_ADAPTER_PORT:-18643}"
    relay_port="${W8_RELAY_PORT:-18645}"
    port_in_use "$bind" "$relay_port" && die "relay port $relay_port is in use"
    url_direct="http://$bind:$adapter_port"
    url_relay="http://$bind:$relay_port"
    evidence="$work/evidence"
    export W8_EVIDENCE="$evidence"
    # Globals, not locals: the EXIT trap runs after this function returns.
    L_SECRETS="$work/secrets"
    L_HOST="$host"
    L_RELAY_PID=""
    trap cleanup_local EXIT

    # Each step runs even when an earlier one failed, so the evidence shows
    # every verdict; the exit code is 1 if any failed.
    run() {
        if skipped "$1"; then
            echo "-- skipped: $1 (W8_LOCAL_SKIP)"
            return 0
        fi
        shift
        "$SELF" "$@" || rc=1
    }

    "$SELF" host-up "$host" || return 1
    "$SELF" relay "$relay_port" "$adapter_port" >"$work/relay.log" 2>&1 &
    L_RELAY_PID=$!
    wait_healthy "$url_relay" "the relay"

    # Secrets the scan must not find, collected before setup moves the proofs.
    (umask 077 && for role in $ROLES; do
        printf '%s\n' "$(cat "$host/handoff/$role/proof")" "$(cat "$host/handoff/$role/token")"
    done >"$L_SECRETS")

    "$SELF" client A setup "$work/client-A" "$host/handoff/A" "$url_direct" || rc=1
    "$SELF" client B setup "$work/client-B" "$host/handoff/B" "$url_relay" || rc=1
    "$SELF" client C setup "$work/client-C" "$host/handoff/C" "$url_direct" || rc=1

    local relay_before_a relay_after_a relay_after_b
    relay_before_a="$(relay_count "$work/relay.log")"
    run presence-A client A presence "$work/client-A"
    relay_after_a="$(relay_count "$work/relay.log")"
    run presence-B client B presence "$work/client-B"
    relay_after_b="$(relay_count "$work/relay.log")"
    run third-attach client C third-attach "$work/client-C"
    run mailbox-send client A mailbox-send "$work/client-A"
    run mailbox-receive client B mailbox-receive "$work/client-B"
    run checkpoint-publish client A checkpoint-publish "$work/client-A"
    run checkpoint-read client B checkpoint-read "$work/client-B"
    run checkpoint-compare client A checkpoint-compare "$work/client-A"
    run snapshot host-snapshot "$host" takeover
    run refusal-takeover client A refusal-takeover "$work/client-A"
    run unchanged-takeover host-unchanged "$host" takeover
    run host-revoke host-revoke "$host" B
    run snapshot-revoke host-snapshot "$host" after-revoke
    run after-revoke client B after-revoke "$work/client-B"
    run unchanged-revoke host-unchanged "$host" after-revoke

    # The relay's own count, read around one step of each client: A's calls
    # never cross it, B's do.
    begin_step relay B "$evidence" 15-relay-B
    check "client A's presence step opened no relay connection" "$relay_before_a" "$relay_after_a"
    check "client B's presence step went through the relay" true \
        "$([ "$relay_after_b" -gt "$relay_after_a" ] && echo true || echo false)"
    observe relay "$(jq -cn --argjson a "$((relay_after_a - relay_before_a))" --argjson b "$((relay_after_b - relay_after_a))" \
        '{connections_during_A_presence: $a, connections_during_B_presence: $b}')"
    finish_step || rc=1

    # Off-host restore, simulated: a copy of the host's canonical state.
    cp -Rp "$host/galaxies/$NOYAU/.cosmon/state" "$work/restored-state"
    run restore-check restore-check "$work/restored-state"
    run restore-drill restore-drill "$work/restored-state"

    "$SELF" scan "$evidence" "$L_SECRETS" || rc=1

    find "$evidence" -name '*.json' ! -name summary.json -print0 | LC_ALL=C sort -z |
        xargs -0 jq -s '{schema: "cosmon.w8-summary/v1",
            verdict: (if all(.[]; .verdict == "pass") then "pass" else "fail" end),
            steps: [.[] | {step, role, verdict}]}' >"$evidence/summary.json"
    if [ "$(jq -r .verdict "$evidence/summary.json")" != pass ]; then rc=1; fi
    echo "summary: $(jq -r .verdict "$evidence/summary.json") — $evidence/summary.json"
    return "$rc"
}

# --- dispatch -----------------------------------------------------------------

main() {
    [ $# -ge 1 ] || { sed -n '3,46p' "$SELF" | sed 's/^# \{0,1\}//'; exit 2; }
    local cmd="$1"
    shift
    case "$cmd" in
        host-up) cmd_host_up "$@" ;;
        host-token) cmd_host_token "$@" ;;
        host-snapshot) cmd_host_snapshot "$@" ;;
        host-unchanged) cmd_host_unchanged "$@" ;;
        host-revoke) cmd_host_revoke "$@" ;;
        host-down) cmd_host_down "$@" ;;
        client) cmd_client "$@" ;;
        restore-check) cmd_restore_check "$@" ;;
        restore-drill) cmd_restore_drill "$@" ;;
        relay) cmd_relay "$@" ;;
        scan) cmd_scan "$@" ;;
        local) cmd_local "$@" ;;
        -h | --help | help) sed -n '3,46p' "$SELF" | sed 's/^# \{0,1\}//' ;;
        *) die "unknown command: $cmd (try --help)" ;;
    esac
}

main "$@"
