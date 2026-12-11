<!-- SPDX-License-Identifier: AGPL-3.0-only -->
# ADR-193 — A quota tier deflects the home seat, and only for formulas that declare a seat set

**Status:** Accepted (2026-12-11) for the parts marked *(operator)*: the
tier's position, the scoping of ADR-150 rule 6, the ordinal urgency rule, and
the consequence that deliberation and committee formulas stay where they are.
Parts marked *(proposed)* are this ADR's completions of the deliberation's
recommendations; they bind C2 and C3 unless the operator amends them. Nothing
is implemented yet.
**Date:** 2026-12-11.
**Decider:** Noogram.
**Authoring molecule:** `task-20261211-0e80`.
**Parent deliberation:** `delib-20261208-c680` (a panel of five; this is its
child C0).
**Depends on:** [ADR-142](142-incarnation-launch-time-decision.md),
[ADR-150](150-directional-routing-policy-and-carrier-parity.md),
[ADR-151](151-critical-task-declaration-monotone-provenance.md),
[ADR-152](152-budget-aware-sor-authoritative-receipt.md).
**Scopes:** ADR-150 rule 6.
**Qualifies:** ADR-152, its ordering stages 2–3 under `SCORE_VERSION = 2`
and its description of downstream receipt consumption.
**Leaves aside:** [ADR-062](062-quotaclock-9th-clock.md) and
[ADR-074](074-quotaclock-9th-clock.md), both Proposed.
**Blocks:** C2 (extend `sor` for plan quota), C3 (the tier in `cs tackle`).

## 1. Context

When one provider's subscription window is spent, the operator redirects
dispatches by hand: passing `--adapter`, exporting `$COSMON_DEFAULT_ADAPTER`,
or sending a worker a message. Each of these records an automatic choice as an
operator pin (`Cli`, `EnvVar` or `Config` source) and leaves no record of why.

The deliberation placed the automatic choice inside `cs tackle` (5 of 5
panelists): a new tier in the pure selection fold
(`crates/cosmon-core/src/tackle_plan.rs`, `resolve_selection`), with readings
loaded by the effectful tackle shell and passed in as values, a private
machine-level file store, and no daemon. A tool outside cosmon that writes
`$COSMON_DEFAULT_ADAPTER` or config was rejected because it counterfeits an
operator pin and leaves no receipt.

Two accepted texts constrain that tier. ADR-150 fixes the fold:

> ```text
> explicit tackle flag > literal formula-step pin > env > galaxy config
> > global config > safe floor
> ```

and its rule 6:

> 6. Absence selects the existing safe floors. It never installs a global
>    provider preference.

Its Consequences also say: "C3 may add a SOR policy that ranks eligible
venues, but its output must still be one partial Incarnation entering this
same fold." ADR-152 fixes the ranking: survivors "are ordered by
`(score desc, adapter asc, model asc)`", the score being a versioned sum of
integer terms, and "The receipt is the durable audit substrate C4 and
`showroom` consume".

Facts from the code at this commit:

- `resolve_adapter_selection` resolves flag > formula-step pin >
  `$COSMON_DEFAULT_ADAPTER` > galaxy `Config` > `GlobalConfig` > built-in
  floor `local` (`Default`). `resolve_selection` then applies the molecule
  pin, below a flag and above everything else.
- `sor`'s `headroom_term` is `budget_cap` minus a count of cosmon's own
  dispatches, not provider quota. `SorCandidate` has no reset field,
  `ObservationSource` has no worker-sample variant, and `SCORE_VERSION = 1`.
- Plan samples carry no account field.
- Among this galaxy's formulas only `cross-provider-committee` pins an
  adapter, so deliberation formulas reach their adapter through the galaxy
  default. Unlabelled work defaults to `Routine` criticality (synthesis, not
  re-checked here).

## 2. Decision

### D1. The tier's position *(operator)*

```text
--adapter flag
> molecule adapter pin
> formula-step adapter pin
> $COSMON_DEFAULT_ADAPTER
> quota tier
> galaxy default (the home seat)
> global default
> built-in floor `local`
```

1. The tier runs only when every level above it is empty. When one is set,
   the tier does not run and that level's source is recorded unchanged.
2. **A model pin disables the tier.** A model pin is a model whose
   `ModelSelectionSource` is `Flag`, `MoleculePin` or `FormulaPin`, and
   *(proposed)* also `EnvVar` (`$COSMON_DEFAULT_MODEL` or the legacy
   `$ANTHROPIC_MODEL`), which is the model twin of `$COSMON_DEFAULT_ADAPTER`.
   Only `Config`, `GlobalConfig` and `Default` model sources leave the tier
   active.
3. **The `local` floor is never deflected.** The home seat is the adapter the
   levels below the tier resolve. When they resolve to the built-in floor
   (`Default`, adapter `local`), the tier does not run: "no config = local
   autonomy" holds as before. *(proposed)* A home seat that is `local` by
   configuration is protected the same way.
4. **A deflected choice is never written back**, not as a molecule pin, a
   formula pin, an environment variable or a config value. It exists only in
   the `AdapterSelected` event, under a new source (`Quota { receipt_hash }`,
   named by C3), and in the receipt. The next tackle of the same molecule
   decides again from the readings of that moment.
5. **The tier abstains or it refuses; it never improvises.**
   - *Abstain:* the dispatch proceeds on the home seat with adapter, model and
     source exactly as without the tier, and the reason is recorded beside the
     decision. The tier abstains when the formula declared no seat set, on
     committee criticality (a second guard beside D2), and when no candidate
     has a usable reading and none is exhausted.
   - *Refuse:* when the tier runs and `sor::select` returns
     `NoAdmissibleCandidate` (every declared seat rejected, for instance all
     exhausted), the tackle refuses with a typed reason and the molecule stays
     ready. It never falls back to the home seat or to an undeclared seat,
     which is ADR-152's "never falls back to a global provider default".
6. *(proposed)* The tier acts only when the home seat's adapter appears in the
   declared seat set, so a deflection only ever moves between seats the
   operator called equal, including the seat the dispatch would otherwise run
   on. When the winner has the home seat's adapter, nothing is deflected: the
   source stays `Config`/`GlobalConfig` and the model is resolved as today.
7. *(proposed)* When the tier deflects, the dispatched model is the winning
   seat's declared model and its source names the tier (a
   `ModelSelectionSource` variant added by C3), never `Config`.

The tier's output is one partial `Incarnation` entering the same fold, which
is what ADR-150's Consequences require of a SOR policy. It calls the extended
`sor::select` (D4) and is its first production caller; there is no second
selector.

### D2. ADR-150 rule 6 is scoped, not removed *(operator)*

Rule 6 ("Absence selects the existing safe floors. It never installs a global
provider preference.") now reads: for a formula with no declared seat set,
absence of a pin selects the existing floors exactly as before. The quota tier
acts only for formulas that declared an eligible seat set. That declaration is
the positive act ADR-150 asks for ("a named, positively selected policy which
produces a partial Incarnation"), so the tier installs no global provider
preference: it does nothing for undeclared formulas, persists nothing (D1.4),
and decides again on every tackle.

ADR-150's fold therefore becomes, in full:
`flag > molecule pin > literal formula-step pin > env > quota tier (declared
formulas only) > galaxy config > global config > safe floor`.

**Consequence *(operator)*:** deliberation and committee formulas stay on
their current adapter until someone declares an equal-tier seat set for them.
This is intended.

### D3. Seat sets: what is declared, and where

A **seat** is an `(adapter, model)` pair with both halves named. A **seat
set** is declared per formula id; its members are declared equal-tier and
form one equivalence class. The tier's candidates are exactly the declared
seats. Routing never reads `[adapters.<name>].default_model` to complete a
seat.

Which formulas get a seat set, and which pairs are equal, is the operator's
call. This ADR declares none and recommends none.

*(proposed)* **Where:** in the operator's global user config, the file
ADR-150 calls "global config", in one table keyed by formula id. Shape, with
placeholders only (C3 may rename the table; the placement is the decision):

```toml
[routing.seat_sets]
"<formula-id>" = [
  { adapter = "<adapter-a>", model = "<model-id-a>" },
  { adapter = "<adapter-b>", model = "<model-id-b>" },
]
```

Reasons: equivalence between models of different providers is a judgment
about the operator's own subscriptions, so it is machine-private; the plan
store is machine-wide, so the declaration should be too; and a single
declaration site needs no conflict rule. A declaration inside a formula or a
galaxy config is not provided. Adding one later needs a typed pre-spawn
conflict rule in the style of ADR-150 rule 4.

Only subscription-billed and local adapters are admissible seats. An adapter
whose config carries `api_key_env` is rejected at admission, and credits are
never counted as headroom (deliberation, 5 of 5; C2 implements).

### D4. Urgency is ordinal *(operator)*, and this is how it enters `sor`

The rule: among admitted seats of one equivalence class, the earlier observed
long-window `resets_at` wins, then headroom decides.

Mapping under `SCORE_VERSION = 2`:

- **Stage 1, admission,** keeps its shape and gains the plan rejections C2
  lists: exhausted window, `limit_reached`, short window below the reserve
  floor, would-spend, billing class, and the herd-guard lease (through
  `capacity_ok`). The short window is an admission gate only, never a ranking
  term. Urgency never readmits a rejected seat.
- **Equivalence class:** one `select` call ranges over one declared seat set,
  which is one class. `sor` needs no class field.
- **Stages 2–3, ordering,** replace ADR-152's `(score desc, adapter asc,
  model asc)` with the lexicographic key:
  1. urgency: seats with a usable long-window reading first, ordered by
     observed `resets_at` ascending; equal instants tie. *(proposed)* Seats
     without a usable reading come after all of them. Sensing is passive, so
     a seat that loses every tackle is not re-sampled: once the home seat's
     reading ages out while another seat's is fresh, the tier keeps choosing
     the other seat until admission rejects it. It drains one seat instead of
     alternating by reset. The alternative is in §5, question 6;
  2. plan headroom: the long window's remaining share, an integer in
     per-mille, descending;
  3. the version-1 additive total, descending (quality, local budget
     headroom, availability, cost, stale penalty), unchanged;
  4. adapter ascending, then model ascending.

  Plan quantities never enter the additive total, so no weight can let a
  stale or late-resetting reading outrank an earlier one, and the additive
  stale penalty never applies to plan readings.
- **Usable reading** (from the deliberation's D3; C2 implements): a reading
  supports positive headroom only if its capture time is within a bound, not
  in the future, and its window is unchanged. An exhausted or `limit_reached`
  reading remains a valid rejection until its `resets_at`, however old it is,
  because usage only rises within a window. A future-dated reading is never
  `Fresh`.
- **Version 1 is preserved.** When no candidate carries a plan observation,
  which is every caller before C3, keys 1 and 2 tie for every candidate and
  the order is exactly version 1's. Recorded version-1 receipts are
  re-emitted as recorded (ADR-152 replay) and never re-scored. Scores of
  different versions remain incomparable.

The accepted trade-off: the ordinal rule does not tell "nearly full, resets
soon" from "empty, resets late". It spends the headroom that the next reset
would erase first, as long as admission lets the seat in; the reserve floor in
admission is what keeps a nearly full seat from being driven to exhaustion.
The cardinal pacing ratio was considered and not chosen.

### D5. Receipt privacy

Plan terms are low-entropy (a used fraction, a reset instant, a window
length) and there is one receipt per dispatch. A series of receipts that
carries them reconstructs the operator's consumption curve and reset
schedule, and from those the plan tier. A plain content hash over such a term
is reversible by enumeration.

One rule, in three parts, for every receipt that carries a plan observation:

1. It stores no raw plan term: no used fraction, no `resets_at`, no window
   length, no credit amount, no plan name. Per plan observation it stores the
   source, the usability status, the ordinal ranks of D4 keys 1 and 2, and the
   typed rejection, if any. The decision fields are unchanged.
2. Any digest it holds over a plan observation is keyed with a machine-local
   secret, never a plain hash. ADR-152's seal over the whole receipt stays
   as it is, since the receipt then contains ranks, not terms.
3. It stays on the machine: it is written under the molecule's directory in
   the state root, is never tracked, and is not copied into spore exports,
   tenant result artifacts or the `showroom` feed.

Both halves are needed: part 3 alone fails the first time a molecule
directory is copied off the machine, and part 1 alone still leaves account
keys and rank series in exported files.

This qualifies ADR-152's sentence "The receipt is the durable audit substrate
C4 and `showroom` consume": for a receipt that carries plan observations,
downstream consumers read the decision projection (the `AdapterSelected`
event with its `receipt_hash` and the chosen `Incarnation`), not the receipt
body. Receipts without plan observations are unaffected. Raw readings live in
the machine store and never in `events.jsonl`.

### D6. The public/private split

**Public** (in this repository): the plan parsers; the tier in
`resolve_selection`; `sor` version 2; the `AccountKey` type and its
derivation, a digest keyed with a machine-local secret, never an e-mail, a
path or an unkeyed hash; the formats of the machine store and of the
admission ledger; the billing class; the receipt schema; the new selection
sources.

**Private** (on the machine only; never tracked, never in an exported receipt
or event): account identities; the alias → `AccountKey` map and the
machine-local secret; store contents (samples and ledger); `cb`
configuration and enrolment; seat-set declarations (in global config, D3);
raw plan terms.

Test fixtures are synthetic. A real status-line or rollout payload never
enters the repository; `scripts/publish.sh --check` does not detect numbers.
This ADR applies the split to itself: it names no account, no path under a
home directory, no host, no plan tier and no usage figure.

### D7. ADR-062 and ADR-074 are left aside

This ADR supersedes neither, and routing does not wait for either. They
answer a different question: how to classify a worker halted mid-flight by an
exhausted quota (`QuotaClock`, `Starved`, `I_QuotaProgress`). The tier
chooses a seat before spawn from readings already observed. Neither depends
on the other.

Three of their sentences could be read as forbidding the tier. They do not:

- ADR-062 §6, anti-goal 9: "Does not auto-rotate accounts in `cs tackle`."
  The tier chooses a provider seat, not an account. The account layer (`cb`)
  stays external; the receipt only records which account it returned.
- ADR-062 §2.5: "predictive rotation is a runtime policy in residence", and
  §2.7 defers a "Predictive rotation policy". The tier predicts nothing. It
  orders by the `resets_at` and used fraction the provider reported, and it
  rejects on observed exhaustion; it never estimates when a window will run
  out.
- ADR-074 §4.3: the Resident Runtime chooses "account rotation,
  cross-currency exchange, and predictive policies … The transactional core
  never owns this logic." That section is about an aggregator over
  `QuotaClock`. The tier is the closest thing to cross-provider exchange in
  the code, but it lives in the pure policy module ADR-152 already placed in
  `cosmon-core` (`sor`), keeps its I/O in the tackle shell, reads no
  `QuotaClock` and changes no lifecycle state.

The tier also respects ADR-062 anti-goals 7 (budget state stays out of
`events.jsonl`) and 8 (no daemon). If ADR-062 or ADR-074 is accepted later,
anti-goal 9 and §4.3 are to be read with the scoping above, or amended then.

## 3. Proposed completions, listed

Each item below goes beyond the operator's decisions and the deliberation's
outcomes, and stands until the operator amends it:

1. Model environment variables count as model pins (D1.2).
2. A home seat that is `local` by configuration is never deflected (D1.3).
3. The tier acts only when the home seat's adapter is in the seat set, and a
   winner with the home seat's adapter deflects nothing (D1.6).
4. A deflected model's source names the tier (D1.7).
5. Seat sets are declared in global user config only (D3).
6. The receipt rule combines rank-only content, keyed digests and
   machine-only residence (D5).
7. Seats without a usable reading sort after every seat with one (D4 key 1).

## 4. Consequences

- With no seat set declared, a pin above the tier, a model pin, a `local`
  home seat, or no usable reading, a dispatch selects the same adapter, model
  and source as before this ADR.
- Pilot habits mask the tier: `--adapter` or `--model` passed out of habit
  (a dispatch that names a model tier carries a model pin), or a pilot shell
  that exports `$COSMON_DEFAULT_ADAPTER` or a model variable. The live
  check of C3 counts selection sources, not adapter names.
- `AdapterSelectionSource` is `#[non_exhaustive]` with
  `#[serde(tag = "source")]`. Every event-log reader must be checked for a
  catch-all before the new variant ships (C3).
- The seat-set table becomes part of the config surface that governs
  dispatch, so the resident runtime's config-drift rule
  (`docs/architectural-invariants.md`) must include it beside `[adapters]`.
- `cs help`, `man cs` and the CLI/UI parity audit change when C3 ships.
- Out of scope, as the deliberation recorded: a standing "lean" lever, `cb`
  reading the machine store, routing for adapters without a pre-dispatch
  quota signal, a daemon, and a quota display.

## 5. Open questions for the operator

1. The seat sets: which formulas, and which `(adapter, model)` pairs are
   equal-tier. Until they are declared, C3 changes nothing on a real machine.
2. Whether model environment variables count as model pins (proposed: yes).
3. Whether a seat set may also be declared inside a formula, which would need
   a conflict rule.
4. Whether a configured `local` home seat is protected like the floor
   (proposed: yes).
5. If ADR-062 or ADR-074 is ever accepted: amend anti-goal 9 and §4.3, or
   rely on the reading in D7.
6. D4 key 1: keep seats without a usable reading last (proposed), or have the
   tier abstain to the home seat when the home seat's reading is unusable and
   not exhausted, so that an aged-out home seat is not drained around.
7. Whether `--model` given at tackle time should disable the tier, as D1.2
   says, when the pilot habitually passes a model tier with every dispatch.

## 6. Verification

This ADR changes no code. C2 and C3 carry the falsifiable checks; the ones
that test this ADR's decisions are:

- two admitted seats with different `resets_at` order earlier-first, and
  equal `resets_at` falls to headroom (D4);
- inputs without plan observations produce the version-1 order, and a
  recorded version-1 receipt replays unchanged (D4);
- each pin level, and each model pin, keeps its own source; a galaxy with no
  configured default stays on `local` with source `Default` (D1);
- a second tackle after the readings change decides again, and no pin,
  variable or config value was written by the first (D1.4);
- an undeclared formula, and a deliberation formula, keep source `Config`
  (D2);
- a receipt with plan observations contains no raw plan term and no unkeyed
  digest over one (D5).
