// The memory that flare's in-memory stores and staged writes count together,
// after docs/spec.md §13; the Rust it mirrors is in src/domain/memory.rs,
// src/domain/accounting.rs, src/domain/staging.rs and the memory.rs of each
// backend. Where docs/spec.md and this spec disagree, docs/spec.md is right.
// It is safety within the explored bounds, not a proof.

module budgetMutation {
  type Mutation = NoMutation
    | ExcludesReferences | ExcludesMetadata | ExcludesUsers | ExcludesStaged
    | CompareJustNewItem | ShrinkAlsoRefused | AbortKeepsBytes
    | RescueKeepsBytes | RefusedCommitKeepsFittedWrites | ReleaseStagedTwice
}

module budget {
  import budgetMutation.*
  const NAMES: Set[str]
  const SIZES: Set[int]
  const LIMITS: Set[int]
  const BROKEN: Mutation

  // A document with text, a document with references to others (#548), a
  // Storage object with a long content type (#550), or an Auth user (#549).
  type Kind = Document | Reference | Metadata | User
  // How much a write counts while it is staged, and its document afterwards.
  type Write = { name: str, carried: int, stored: int }
  type Action = Init | Store({ name: str, kind: Kind, bytes: int })
              | Delete(str) | Enter | Stage(Write) | Rescue(int)
              | Commit | Abort | SetLimit(int)

  type State = {
    held: str -> int, kinds: str -> Kind,
    staged: List[Write], inBlock: bool,
    ledger: int, limit: int,
    lastAction: Action, ok: bool,
    before: str -> int, growth: int,
  }

  var s: State

  pure def storeOf(kind: Kind): str = match kind {
    | Document => "Firestore" | Reference => "Firestore"
    | Metadata => "Storage" | User => "Auth" }

  pure def counted(kind: Kind, bytes: int): int =
    if (or { BROKEN == ExcludesReferences and kind == Reference,
             BROKEN == ExcludesMetadata and kind == Metadata,
             BROKEN == ExcludesUsers and kind == User }) 0 else bytes

  pure def carried(staged: List[Write]): int =
    if (BROKEN == ExcludesStaged) 0
    else staged.foldl(0, (sum, write) => sum + write.carried)

  // Only growth is refused: a ledger above a lowered limit could not shrink
  // otherwise (#562).
  pure def fits(ledger: int, previous: int, wanted: int, limit: int): bool =
    if (BROKEN == CompareJustNewItem) wanted <= limit
    else (wanted > previous or BROKEN == ShrinkAlsoRefused)
      implies ledger - previous + wanted <= limit

  pure def after(state: State, last: Action): State =
    { ...state, lastAction: last, ok: true, before: state.held, growth: 0 }

  // The end of a block that commits nothing.
  pure def abandoned(state: State): State = {
    val bytes = carried(state.staged)
    val released = if (BROKEN == AbortKeepsBytes) 0
      else if (BROKEN == ReleaseStagedTwice) bytes + bytes else bytes
    { ...state, staged: [], inBlock: false, ledger: state.ledger - released }
  }

  action init = {
    val nothing = NAMES.mapBy(_ => 0)
    s' = { held: nothing, kinds: NAMES.mapBy(_ => Document), staged: [],
           inBlock: false, ledger: 0, limit: LIMITS.fold(0, (a, b) => if (a > b) a else b),
           lastAction: Init, ok: true, before: nothing, growth: 0 }
  }

  // A write outside of a block. Nothing replaces a user.
  action store(name, kind, bytes) = {
    val previous = counted(s.kinds.get(name), s.held.get(name))
    val wanted = counted(kind, bytes)
    val tried = { ...after(s, Store({ name: name, kind: kind, bytes: bytes })),
                  growth: wanted - previous }
    all {
      not(s.inBlock),
      s.held.get(name) == 0
        or (kind != User and storeOf(kind) == storeOf(s.kinds.get(name))),
      s' = if (fits(s.ledger, previous, wanted, s.limit))
             { ...tried, held: s.held.put(name, bytes), kinds: s.kinds.put(name, kind),
               ledger: s.ledger - previous + wanted }
           else { ...tried, ok: false },
    }
  }

  action remove(name) = {
    val previous = counted(s.kinds.get(name), s.held.get(name))
    val tried = { ...after(s, Delete(name)), growth: -previous }
    all {
      not(s.inBlock), s.held.get(name) > 0, s.kinds.get(name) != User,
      s' = if (fits(s.ledger, previous, 0, s.limit))
             { ...tried, held: s.held.put(name, 0), ledger: s.ledger - previous }
           else { ...tried, ok: false },
    }
  }

  action enter = all {
    not(s.inBlock),
    s' = { ...after(s, Enter), inBlock: true },
  }

  // A document can count more than the write that makes it, for example if a
  // merge makes Maps of the name `a.b.c`, or less, if it removes something.
  action stage(name, bytes, stored) = {
    val write = { name: name, carried: bytes, stored: stored }
    val wanted = carried([write])
    val tried = { ...after(s, Stage(write)), growth: wanted }
    all {
      s.inBlock,
      s.held.get(name) == 0 or storeOf(s.kinds.get(name)) == "Firestore",
      s' = if (fits(s.ledger, 0, wanted, s.limit))
             { ...tried, staged: s.staged.append(write), ledger: s.ledger + wanted }
           // No script can rescue this error, so the block ends.
           else { ...abandoned(tried), ok: false },
    }
  }

  // An error is rescued that was raised after `kept` staged writes.
  action rescue(kept) = {
    val staged = s.staged.slice(0, kept)
    val released = if (BROKEN == RescueKeepsBytes) 0 else carried(s.staged) - carried(staged)
    all {
      s.inBlock,
      s' = { ...after(s, Rescue(kept)), staged: staged, ledger: s.ledger - released },
    }
  }

  // The staged writes no longer count when the store gets them, one after the
  // other. If one does not fit, the store undoes those before it.
  action commit = {
    val begin = { ...after(s, Commit), staged: [], inBlock: false,
                  ledger: s.ledger - carried(s.staged) }
    val end = s.staged.foldl(begin, (now, write) => {
      val previous = counted(now.kinds.get(write.name), now.held.get(write.name))
      val growth = write.stored - previous
      if (not(now.ok)) now
      else if (fits(now.ledger, previous, write.stored, s.limit))
        { ...now, held: now.held.put(write.name, write.stored),
          kinds: now.kinds.put(write.name, Document), ledger: now.ledger + growth,
          growth: if (growth > now.growth) growth else now.growth }
      else { ...now, ok: false, growth: growth }
    })
    all {
      s.inBlock,
      s' = if (end.ok or BROKEN == RefusedCommitKeepsFittedWrites) end
           else { ...begin, ok: false, growth: end.growth },
    }
  }

  action abort = all {
    s.inBlock,
    s' = abandoned(after(s, Abort)),
  }

  action setLimit(limit) = all {
    not(s.inBlock), limit != s.limit,
    s' = { ...after(s, SetLimit(limit)), limit: limit },
  }

  action step = {
    nondet name = NAMES.oneOf()
    nondet kind = Set(Document, Reference, Metadata, User).oneOf()
    nondet bytes = SIZES.oneOf()
    nondet stored = SIZES.oneOf()
    nondet limit = LIMITS.oneOf()
    nondet kept = 0.to(3).oneOf()
    any {
      store(name, kind, bytes), remove(name), enter, stage(name, bytes, stored),
      all { kept <= s.staged.length(), rescue(kept) }, commit, abort, setLimit(limit),
    }
  }

  val I_ledger = s.ledger == NAMES.fold(0, (sum, name) => sum + s.held.get(name))
    + s.staged.foldl(0, (sum, write) => sum + write.carried)
  val I_within_limit = (s.ok and s.growth > 0) implies s.ledger <= s.limit
  val I_refusal_changes_nothing = s.ok or s.held == s.before
  val I_only_growth_is_refused = s.ok or s.growth > 0
  val I_no_underflow = s.ledger >= 0

  val inv = all { I_ledger, I_within_limit, I_refusal_changes_nothing,
                  I_only_growth_is_refused, I_no_underflow }

  run documentIsCountedTest =
    init.then(store("a", Document, 10)).expect(s.ok and s.ledger == 10)
      .then(store("a", Document, 3)).expect(s.ok and s.ledger == 3)
      .then(remove("a")).expect(s.ok and s.ledger == 0)

  run referenceIsCountedTest =
    init.then(store("a", Reference, 10)).expect(s.ok and s.ledger == 10)
      .then(store("b", Document, 2)).expect(not(s.ok) and s.ledger == 10)

  run metadataIsCountedTest =
    init.then(store("a", Metadata, 10)).expect(s.ok and s.ledger == 10)
      .then(store("b", Document, 2)).expect(not(s.ok) and s.ledger == 10)
      .then(remove("a")).expect(s.ok and s.ledger == 0)

  run userIsCountedTest =
    init.then(store("a", User, 10)).expect(s.ok and s.ledger == 10)
      .then(store("b", User, 2)).expect(not(s.ok) and s.ledger == 10)

  run stagedIsCountedTest =
    init.then(enter).then(stage("a", 3, 3)).expect(s.ledger == 3)
      .then(commit).expect(s.ok and s.ledger == 3)

  run abortReleasesStagedTest =
    init.then(enter).then(stage("a", 6, 6)).then(abort).expect(s.ledger == 0)
      .then(store("b", Document, 10)).expect(s.ok)

  run rescueReleasesStagedTest =
    init.then(enter).then(stage("a", 3, 3)).then(stage("b", 6, 6))
      .then(rescue(1)).expect(s.ledger == 3)
      .then(stage("b", 6, 6)).expect(s.ok)
      .then(commit).expect(s.ok and s.ledger == 9)

  run refusedStageEndsBlockTest =
    init.then(enter).then(stage("a", 6, 6)).then(stage("b", 6, 6))
      .expect(not(s.ok) and s.ledger == 0 and not(s.inBlock))

  // The documents that the writes make count more than the writes.
  run refusedCommitUndoesEveryWriteTest =
    init.then(store("a", Document, 2)).then(enter)
      .then(stage("a", 3, 6)).then(stage("b", 3, 6)).expect(s.ledger == 8)
      .then(commit).expect(not(s.ok) and s.ledger == 2 and s.held.get("b") == 0)

  run shrinksUnderLoweredLimitTest =
    init.then(store("a", Document, 10)).then(setLimit(2))
      .then(store("a", Document, 6)).expect(s.ok and s.ledger == 6)
      .then(store("b", Document, 2)).expect(not(s.ok) and s.ledger == 6)
      .then(remove("a")).expect(s.ok and s.ledger == 0)

  // A staged write is held beside the document that it replaces.
  run shrinkInBlockIsRefusedUnderLoweredLimitTest =
    init.then(store("a", Document, 10)).then(setLimit(2)).then(enter)
      .then(stage("a", 2, 2)).expect(not(s.ok) and s.ledger == 10)
}

module budget_ok { import budgetMutation.* import budget(NAMES=Set("a","b"),SIZES=Set(2,3,6,10),LIMITS=Set(2,10),BROKEN=NoMutation).* }
module budget_mut_excludes_references { import budgetMutation.* import budget(NAMES=Set("a","b"),SIZES=Set(2,3,6,10),LIMITS=Set(2,10),BROKEN=ExcludesReferences).* }
module budget_mut_excludes_metadata { import budgetMutation.* import budget(NAMES=Set("a","b"),SIZES=Set(2,3,6,10),LIMITS=Set(2,10),BROKEN=ExcludesMetadata).* }
module budget_mut_excludes_users { import budgetMutation.* import budget(NAMES=Set("a","b"),SIZES=Set(2,3,6,10),LIMITS=Set(2,10),BROKEN=ExcludesUsers).* }
module budget_mut_excludes_staged { import budgetMutation.* import budget(NAMES=Set("a","b"),SIZES=Set(2,3,6,10),LIMITS=Set(2,10),BROKEN=ExcludesStaged).* }
module budget_mut_compare_just_new_item { import budgetMutation.* import budget(NAMES=Set("a","b"),SIZES=Set(2,3,6,10),LIMITS=Set(2,10),BROKEN=CompareJustNewItem).* }
module budget_mut_shrink_also_refused { import budgetMutation.* import budget(NAMES=Set("a","b"),SIZES=Set(2,3,6,10),LIMITS=Set(2,10),BROKEN=ShrinkAlsoRefused).* }
module budget_mut_abort_keeps_bytes { import budgetMutation.* import budget(NAMES=Set("a","b"),SIZES=Set(2,3,6,10),LIMITS=Set(2,10),BROKEN=AbortKeepsBytes).* }
module budget_mut_rescue_keeps_bytes { import budgetMutation.* import budget(NAMES=Set("a","b"),SIZES=Set(2,3,6,10),LIMITS=Set(2,10),BROKEN=RescueKeepsBytes).* }
module budget_mut_refused_commit_keeps_fitted { import budgetMutation.* import budget(NAMES=Set("a","b"),SIZES=Set(2,3,6,10),LIMITS=Set(2,10),BROKEN=RefusedCommitKeepsFittedWrites).* }
module budget_mut_release_staged_twice { import budgetMutation.* import budget(NAMES=Set("a","b"),SIZES=Set(2,3,6,10),LIMITS=Set(2,10),BROKEN=ReleaseStagedTwice).* }
