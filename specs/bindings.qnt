// The variables of a script, and what their values count together, after
// docs/spec.md §13; the Rust it mirrors is in src/domain/bindings.rs and
// src/domain/accounting.rs. Where docs/spec.md and this spec disagree,
// docs/spec.md is right. It is safety within the explored bounds, not a proof.

module bindingsMutation {
  type Mutation = NoMutation
    | ExcludesReferences | LeaveReleasesOneScope | RebindKeepsPrevious
    | RefusedNodesKeepBytes | RefusedValueStaysBound | CompareJustNewValue
    | ShrinkAlsoRefused
}

module bindings {
  import bindingsMutation.*
  const NAMES: Set[str]
  const NODES: Set[int]
  const BYTES: Set[int]
  const DEPTH: int
  const BROKEN: Mutation

  // A value with everything that it contains, or a reference (#548).
  type Kind = Plain | Reference
  type Cost = { nodes: int, bytes: int }
  type Value = { kind: Kind, cost: Cost }
  type Action = Init | Enter | Leave(int) | Bind({ name: str, value: Value }) | SetLimits(Cost)

  // The global scope comes first. A name without a variable has no nodes.
  type State = {
    scopes: List[str -> Value],
    live: Cost, limits: Cost,
    lastAction: Action, ok: bool,
    globalBefore: str -> Value, growth: Cost,
  }

  var s: State

  pure def cost(nodes: int, bytes: int): Cost = { nodes: nodes, bytes: bytes }
  pure def plus(a: Cost, b: Cost): Cost = cost(a.nodes + b.nodes, a.bytes + b.bytes)
  pure def minus(a: Cost, b: Cost): Cost = cost(a.nodes - b.nodes, a.bytes - b.bytes)
  pure val noVariables: str -> Value = NAMES.mapBy(_ => { kind: Plain, cost: cost(0, 0) })

  pure def counted(value: Value): Cost =
    if (BROKEN == ExcludesReferences and value.kind == Reference) cost(value.cost.nodes, 0)
    else value.cost

  pure def total(scopes: List[str -> Value]): Cost =
    scopes.foldl(cost(0, 0), (sum, scope) =>
      NAMES.fold(sum, (sum2, name) => plus(sum2, scope.get(name).cost)))

  // Only growth is refused: more than a lowered limit could not shrink
  // otherwise (#562).
  pure def fits(live: int, previous: int, wanted: int, limit: int): bool =
    if (BROKEN == CompareJustNewValue) wanted <= limit
    else (wanted > previous or BROKEN == ShrinkAlsoRefused)
      implies live - previous + wanted <= limit

  pure def after(state: State, last: Action): State =
    { ...state, lastAction: last, ok: true, globalBefore: state.scopes[0], growth: cost(0, 0) }

  // The state without the innermost `count` scopes.
  pure def without(state: State, count: int): State = {
    val kept = state.scopes.length() - count
    val left = state.scopes.slice(kept, state.scopes.length())
    val released = if (BROKEN == LeaveReleasesOneScope and count > 1)
      total([left[count - 1]]) else total(left)
    { ...state, scopes: state.scopes.slice(0, kept), live: minus(state.live, released) }
  }

  action init = s' = {
    scopes: [noVariables], live: cost(0, 0), limits: cost(10, 10),
    lastAction: Init, ok: true, globalBefore: noVariables, growth: cost(0, 0),
  }

  action enter = all {
    s.scopes.length() < DEPTH,
    s' = { ...after(s, Enter), scopes: s.scopes.append(noVariables) },
  }

  // More than one scope ends at once if a panic unwinds the evaluator.
  action leave(count) = all {
    count < s.scopes.length(),
    s' = without(after(s, Leave(count)), count),
  }

  // Only the REPL replaces a variable, and only a global one.
  action bind(name, value) = {
    val innermost = s.scopes.length() - 1
    val scope = s.scopes[innermost]
    val previous = counted(scope.get(name))
    val wanted = counted(value)
    val fitsBytes = fits(s.live.bytes, previous.bytes, wanted.bytes, s.limits.bytes)
    val fitsNodes = fits(s.live.nodes, previous.nodes, wanted.nodes, s.limits.nodes)
    val tried = { ...after(s, Bind({ name: name, value: value })), growth: minus(wanted, previous) }
    val released = if (BROKEN == RebindKeepsPrevious) cost(0, 0) else previous
    val bound = { ...tried, live: plus(minus(s.live, released), wanted),
                  scopes: s.scopes.replaceAt(innermost, scope.put(name, value)) }
    val refused = if (BROKEN == RefusedValueStaysBound) bound
      else if (BROKEN == RefusedNodesKeepBytes and fitsBytes)
        { ...tried, live: cost(s.live.nodes, bound.live.bytes) }
      else tried
    all {
      innermost == 0 or previous.nodes == 0,
      s' = if (fitsBytes and fitsNodes) bound
           // No script can rescue this error, so just the global scope is left.
           else { ...without(refused, innermost), ok: false },
    }
  }

  action setLimits(limits) = all {
    s.scopes.length() == 1, limits != s.limits,
    s' = { ...after(s, SetLimits(limits)), limits: limits },
  }

  action step = {
    nondet name = NAMES.oneOf()
    nondet kind = Set(Plain, Reference).oneOf()
    nondet nodes = NODES.oneOf()
    nondet bytes = BYTES.oneOf()
    nondet count = 1.to(DEPTH - 1).oneOf()
    any {
      enter, leave(count), bind(name, { kind: kind, cost: cost(nodes, bytes) }),
      setLimits(cost(nodes, bytes)),
    }
  }

  val I_live = s.live == total(s.scopes)
  val I_within_limits = s.ok implies and {
    s.growth.nodes > 0 implies s.live.nodes <= s.limits.nodes,
    s.growth.bytes > 0 implies s.live.bytes <= s.limits.bytes,
  }
  val I_refusal_changes_nothing = s.ok or s.scopes == [s.globalBefore]
  val I_only_growth_is_refused = s.ok or s.growth.nodes > 0 or s.growth.bytes > 0

  val inv = all { I_live, I_within_limits, I_refusal_changes_nothing, I_only_growth_is_refused }

  pure def plain(nodes: int, bytes: int): Value = { kind: Plain, cost: cost(nodes, bytes) }

  run variableIsCountedTest =
    init.then(bind("a", plain(2, 6))).expect(s.ok and s.live == cost(2, 6))
      .then(bind("b", plain(2, 6))).expect(not(s.ok) and s.live == cost(2, 6))

  run referenceIsCountedTest =
    init.then(bind("a", { kind: Reference, cost: cost(1, 10) })).expect(s.live == cost(1, 10))
      .then(bind("b", plain(1, 1))).expect(not(s.ok))

  run variableIsReplacedTest =
    init.then(bind("a", plain(2, 6))).then(bind("a", plain(1, 10)))
      .expect(s.ok and s.live == cost(1, 10))

  run everyScopeIsReleasedTest =
    init.then(bind("a", plain(1, 1)))
      .then(enter).then(bind("a", plain(2, 1)))
      .then(enter).then(bind("a", plain(2, 6))).expect(s.live == cost(5, 8))
      .then(leave(2)).expect(s.live == cost(1, 1))

  run refusalLeavesTheGlobalScopeTest =
    init.then(bind("a", plain(1, 1))).then(enter).then(bind("a", plain(2, 1)))
      .then(bind("b", plain(10, 6)))
      .expect(not(s.ok) and s.scopes.length() == 1 and s.live == cost(1, 1))

  run shrinksUnderLoweredLimitTest =
    init.then(bind("a", plain(10, 10))).then(setLimits(cost(1, 1)))
      .then(bind("a", plain(2, 6))).expect(s.ok and s.live == cost(2, 6))
      .then(bind("b", plain(1, 1))).expect(not(s.ok) and s.live == cost(2, 6))
}

module bindings_ok { import bindingsMutation.* import bindings(NAMES=Set("a","b"),NODES=Set(1,2,10),BYTES=Set(1,6,10),DEPTH=3,BROKEN=NoMutation).* }
module bindings_mut_excludes_references { import bindingsMutation.* import bindings(NAMES=Set("a","b"),NODES=Set(1,2,10),BYTES=Set(1,6,10),DEPTH=3,BROKEN=ExcludesReferences).* }
module bindings_mut_leave_releases_one_scope { import bindingsMutation.* import bindings(NAMES=Set("a","b"),NODES=Set(1,2,10),BYTES=Set(1,6,10),DEPTH=3,BROKEN=LeaveReleasesOneScope).* }
module bindings_mut_rebind_keeps_previous { import bindingsMutation.* import bindings(NAMES=Set("a","b"),NODES=Set(1,2,10),BYTES=Set(1,6,10),DEPTH=3,BROKEN=RebindKeepsPrevious).* }
module bindings_mut_refused_nodes_keep_bytes { import bindingsMutation.* import bindings(NAMES=Set("a","b"),NODES=Set(1,2,10),BYTES=Set(1,6,10),DEPTH=3,BROKEN=RefusedNodesKeepBytes).* }
module bindings_mut_refused_value_stays_bound { import bindingsMutation.* import bindings(NAMES=Set("a","b"),NODES=Set(1,2,10),BYTES=Set(1,6,10),DEPTH=3,BROKEN=RefusedValueStaysBound).* }
module bindings_mut_compare_just_new_value { import bindingsMutation.* import bindings(NAMES=Set("a","b"),NODES=Set(1,2,10),BYTES=Set(1,6,10),DEPTH=3,BROKEN=CompareJustNewValue).* }
module bindings_mut_shrink_also_refused { import bindingsMutation.* import bindings(NAMES=Set("a","b"),NODES=Set(1,2,10),BYTES=Set(1,6,10),DEPTH=3,BROKEN=ShrinkAlsoRefused).* }
