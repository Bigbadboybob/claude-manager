from datetime import datetime, timedelta, timezone
from dataclasses import replace
import json
from pathlib import Path

from dispatch.compute_scheduler import Box, Policy, limit_reason, queue_eta, queue_order, reservation_state, select_box, slots_needed

NOW = datetime(2026, 11, 25, tzinfo=timezone.utc)
POLICY = Policy(cpus_per_slot=2, mem_gb_per_slot=16, max_slots_per_session=8,
                max_slots_per_lease=4, max_slots_per_team=12)
BOX = Box("lane", "lane-alias", ("0,8", "1,9", "2,10", "3,11"))


def test_pool_keeps_agent_iap_routes_separate_from_executor_key():
    root = Path(__file__).resolve().parents[1]
    pool = json.loads((root / 'dispatch/compute-pool.example.json').read_text())
    executor = json.loads((root / 'deploy/cm-compute-executor.example.json').read_text())
    for box in pool['boxes']:
        assert box['run_argv'][:3] == ['gcloud', 'compute', 'ssh']
        assert '--tunnel-through-iap' in box['run_argv']
        assert all('cmlease-executor' not in arg for arg in box['run_argv'])
    for name, route in executor['routes'].items():
        assert name in {box['name'] for box in pool['boxes']}
        assert route['style'] == 'ssh' and route['user'] == 'cmlease-executor'
        assert route['identity_file'] not in next(box['run_argv'] for box in pool['boxes'] if box['name'] == name)


def lease(ident, **overrides):
    row = dict(id=ident, owner=ident, team=ident, cpus=2, mem_gb=16,
               priority="normal", status="queued", created_at=NOW)
    row.update(overrides)
    return row


def test_fifo_with_priority_classes():
    rows = [lease("n1"), lease("low", priority="low", created_at=NOW-timedelta(hours=1)),
            lease("n2", created_at=NOW+timedelta(seconds=1)),
            lease("gate", priority="v221-gate", created_at=NOW+timedelta(hours=1))]
    assert [r["id"] for r in queue_order(rows)] == ["gate", "n1", "n2", "low"]


def test_reservations_survive_inflight_grant_and_release(caplog):
    existing = [lease("a", status="granting", box="lane", slot_ids=["0,8"]),
                lease("b", status="releasing", box="lane", slot_ids=["1,9"])]
    request = lease("c", cpus=4, mem_gb=32)
    assert select_box(request, existing, [BOX], POLICY) == (BOX, ("2,10", "3,11"))
    assert select_box(lease("d", cpus=6), existing, [BOX], POLICY) is None
    existing[0]["slot_ids"] = None
    assert select_box(request, existing, [BOX], POLICY) is None
    assert 'skipping box lane' in caplog.text
    other = Box('other', 'other', BOX.slots)
    assert select_box(request, existing, [BOX, other], POLICY) == (other, ('0,8', '1,9'))
    assert sum('skipping box lane' in record.message for record in caplog.records) == 1
    existing[0]['slot_ids'] = ['0,8']
    assert select_box(request, existing, [BOX], POLICY) is not None
    existing[0]['slot_ids'] = None
    assert select_box(request, existing, [BOX], POLICY) is None
    assert sum('skipping box lane' in record.message for record in caplog.records) == 2


def test_memory_also_consumes_slots_and_session_limit_is_enforced():
    assert slots_needed(lease("a", cpus=1, mem_gb=17), POLICY) == 2
    existing = [lease("a", owner="same", status="active", box="lane", slot_ids=list(BOX.slots),
                      cpus=8, mem_gb=64)]
    limit = Policy(2, 16, 4, 4, 12)
    assert select_box(lease("b", owner="same"), existing, [BOX, Box("other", "x", BOX.slots)], limit) is None


def test_session_limit_takes_precedence_over_soft_team_deferral():
    policy = Policy(2, 16, 1, 4, 1)
    active = lease('active', owner='same', team='a', status='active', box='lane', slot_ids=['0,8'])
    request = lease('request', owner='same', team='a')
    other = lease('other', team='b')
    assert limit_reason(request, [active, request, other], policy, [BOX]) == 'session_cap'
    assert limit_reason(lease('another', team='a'), [active, request, other], policy, [BOX]) == 'soft_team'


def test_gate_ignores_team_soft_cap_and_session_cap():
    # EP-V221-CAP-EXEMPT-1211 (#57): v221 work is no longer held by the per-session cap.
    policy = Policy(2, 16, 8, 4, 1)
    active = lease('active', owner='same', team='a', status='active', box='lane', slot_ids=['0,8'])
    other = lease('other', team='b')
    gate = lease('gate', team='a', priority='v221-gate', cpus=8, mem_gb=64)
    assert limit_reason(gate, [active, other, gate], policy, [BOX]) is None
    active.update(cpus=10, mem_gb=80, slot_ids=[f'{i},{i+8}' for i in range(5)])
    gate['owner'] = 'same'
    assert limit_reason(gate, [active, other, gate], policy, [BOX]) is None
    normal = dict(gate, id='normal', priority='normal')
    assert limit_reason(normal, [active, other, normal], policy, [BOX]) == 'session_cap'


def test_soft_cap_counts_only_waiters_that_fit_an_enabled_box():
    policy = Policy(2, 16, 8, 4, 1)
    small = Box('small', 'small', ('0,8', '1,9'))
    disabled = Box('disabled', 'disabled', BOX.slots, configured_enabled=False)
    active = lease('active', team='a', status='active', box='small', slot_ids=['0,8'])
    request = lease('request', team='a')
    other = lease('other', team='b', cpus=8, mem_gb=64)
    rows = [active, request, other]
    assert limit_reason(request, rows, policy, [small, disabled]) is None
    assert select_box(request, rows, [small], policy, enabled_boxes=[small, disabled]) == (small, ('1,9',))
    # A fitting waiter still counts when its enabled box is reserved for an
    # earlier request and is absent from this placement's candidate list.
    assert limit_reason(request, rows, policy, [small, BOX]) == 'soft_team'
    assert select_box(request, rows, [small], policy, enabled_boxes=[small, BOX]) is None


def test_eta_is_earliest_possible_release_not_claimed_start():
    rows = [lease("a", status="active", expires_at=NOW+timedelta(minutes=20)),
            lease("b", status="active", expires_at=NOW+timedelta(minutes=10))]
    assert queue_eta(rows, NOW) == NOW+timedelta(minutes=10)
    assert queue_eta([], NOW) is None


def test_request_eta_counts_only_candidate_boxes_and_their_stop_at():
    """#97 (IL-Search 12-14): a jd-pinned request was shown a d7 lease's end.
    Review 49d3594d: the boxes are placement candidates, and a box's stop_at is judged
    at each expiry."""
    from dispatch.compute_scheduler import request_eta
    d7 = Box("d7", "d7", ("0,8",))
    jd = Box("jd", "jd", ("0,8",))
    rows = [lease("on-d7", status="active", box="d7", expires_at=NOW+timedelta(minutes=10)),
            lease("on-jd", status="active", box="jd", expires_at=NOW+timedelta(minutes=80)),
            lease("gone", status="released", box="d7", expires_at=NOW+timedelta(minutes=1))]
    short = lease("short", duration_seconds=300)
    assert request_eta(short, rows, [d7, jd], POLICY, NOW) == NOW+timedelta(minutes=10)
    assert request_eta(short, rows, [jd], POLICY, NOW) == NOW+timedelta(minutes=80)
    assert request_eta(short, rows, [], POLICY, NOW) is None
    # d7 stops 12 min out: a 300 s request starting at +10 would outlive it, so only jd counts.
    stopping = replace(d7, stop_at=NOW+timedelta(minutes=12))
    assert request_eta(short, rows, [stopping, jd], POLICY, NOW) == NOW+timedelta(minutes=80)
    assert request_eta(short, rows, [stopping], POLICY, NOW) is None
    # A 60 s request still fits before d7's stop.
    assert request_eta(lease("tiny", duration_seconds=60), rows, [stopping, jd], POLICY, NOW) == NOW+timedelta(minutes=10)
    # A box that can never admit the request (too small) does not count.
    assert request_eta(lease("wide", cpus=4, duration_seconds=300), rows, [d7, jd], POLICY, NOW) is None
    # The pool eta is unchanged: earliest active end anywhere.
    assert queue_eta(rows, NOW) == NOW+timedelta(minutes=10)


def test_above_normal_lease_size_requires_explicit_justification():
    box = Box('big', 'big', tuple(f'{i},{i+8}' for i in range(8)))
    big = lease('big', cpus=10, mem_gb=80)
    assert select_box(big, [], [box], POLICY) is None
    big['purpose'] = 'ordinary required purpose'
    assert select_box(big, [], [box], POLICY) is None
    big['justification'] = 'explain why five slots are needed'
    assert select_box(big, [], [box], POLICY) == (box, box.slots[:5])


def test_affined_waiter_cannot_trigger_soft_cap_on_another_box():
    policy = Policy(2, 16, 8, 4, 1)
    live = Box('live', 'live', ('0,8', '1,9'))
    active = lease('active', team='a', status='active', box='live', slot_ids=['0,8'])
    request = lease('request', team='a')
    other = lease('other', team='b', iteration_affinity_box='disabled')
    rows = [active, request, other]
    assert limit_reason(request, rows, policy, [live]) is None
    assert select_box(request, rows, [live], policy) == (live, ('1,9',))
    assert select_box(other, rows, [live], policy) is None


def test_whole_box_long_request_is_placed_only_where_overrides_admit_it():
    slots = tuple(f'{i},{i+44}' for i in range(44))
    normal = Box('normal', 'normal', slots)
    whole = Box('whole', 'whole', slots, policy_overrides={
        'max_slots_per_lease': 44, 'max_slots_per_session': 44,
        'max_slots_per_team': 44, 'long_max_seconds': 18000})
    policy = replace(POLICY, burst_max_seconds=1800, long_max_seconds=14400)
    request = lease('whole', cpus=88, mem_gb=704, **{'class': 'long', 'duration_seconds': 18000})
    assert select_box(request, [], [normal], policy) is None
    assert select_box(request, [], [normal, whole], policy) == (whole, slots)
    # Each cap independently restricts placement, including on equally large boxes.
    for key in whole.policy_overrides:
        reduced = replace(whole, policy_overrides={k: v for k, v in whole.policy_overrides.items() if k != key})
        if key == 'max_slots_per_team':  # a soft cap requires another team's eligible waiter
            rows = [request, lease('other')]
        else:
            rows = [request]
        assert select_box(request, rows, [reduced], policy) is None
    assert select_box(lease('small'), [], [normal, whole], policy) == (normal, slots[:1])
    assert select_box(lease('small'), [], [whole, normal], policy) == (whole, slots[:1])


def test_overridden_session_and_team_caps_count_occupied_slots_on_all_boxes():
    policy = Policy(2, 16, 1, 4, 1)
    normal = Box('normal', 'normal', BOX.slots)
    raised = Box('raised', 'raised', BOX.slots, policy_overrides={
        'max_slots_per_session': 3, 'max_slots_per_team': 3})
    request = lease('request', owner='same', team='a', cpus=4, mem_gb=32)
    occupied = lease('busy', owner='same', team='a', status='releasing', box='normal', slot_ids=['0,8'])
    assert select_box(request, [occupied], [normal, raised], policy) == (raised, BOX.slots[:2])
    occupied.update(cpus=4, mem_gb=32, slot_ids=['0,8', '1,9'])
    assert select_box(request, [occupied], [normal, raised], policy) is None
    request['owner'] = 'different'
    other = lease('other', team='b')
    rows = [occupied, request, other]
    assert limit_reason(request, rows, policy, [raised], box=raised) == 'soft_team'
    assert select_box(request, rows, [raised], policy) is None
    occupied.update(cpus=2, mem_gb=16, slot_ids=['0,8'])
    assert select_box(request, rows, [raised], policy) == (raised, BOX.slots[:2])


def test_waiter_eligibility_uses_its_own_target_box_policy():
    policy = Policy(2, 16, 1, 1, 1, 1800, 14400)
    normal = Box('normal', 'normal', BOX.slots)
    raised = Box('raised', 'raised', BOX.slots, policy_overrides={
        'max_slots_per_session': 4, 'max_slots_per_lease': 4, 'long_max_seconds': 18000})
    active = lease('active', team='a', status='active', box='normal', slot_ids=['0,8'])
    request = lease('request', team='a')
    other = lease('other', team='b', cpus=8, mem_gb=64, **{'class': 'long', 'duration_seconds': 18000})
    rows = [active, request, other]
    assert limit_reason(request, rows, policy, [normal]) is None
    assert limit_reason(request, rows, policy, [normal, raised], box=normal) == 'soft_team'
    assert select_box(request, rows, [normal], policy, enabled_boxes=[normal, raised]) is None
    # A duration override does not widen burst duration.
    other['class'] = 'burst'
    assert select_box(other, rows, [raised], policy) is None
    assert limit_reason(request, rows, policy, [normal, raised], box=normal) is None


def test_lower_overrides_apply_without_changing_other_boxes():
    restricted = Box('restricted', 'restricted', BOX.slots, policy_overrides={
        'max_slots_per_session': 1, 'max_slots_per_lease': 1, 'long_max_seconds': 60})
    policy = replace(POLICY, long_max_seconds=14400)
    request = lease('request', cpus=4, mem_gb=32, **{'class': 'long', 'duration_seconds': 300})
    assert select_box(request, [], [restricted, BOX], policy) == (BOX, BOX.slots[:2])


def test_memory_per_slot_uses_target_box_for_fit_and_reserved_slot_count():
    slots = tuple(f'{i},{i+8}' for i in range(8))
    jd_cpu = Box('jd-cpu', 'jd-cpu', slots, policy_overrides={'mem_gb_per_slot': 7})
    normal = Box('normal', 'normal', slots)
    request = lease('jd', cpus=16, mem_gb=48, justification='whole-box validation')
    assert select_box(request, [], [jd_cpu], POLICY) == (jd_cpu, slots)
    request['mem_gb'] = 64
    assert select_box(request, [], [jd_cpu], POLICY) is None
    assert select_box(request, [], [jd_cpu, normal], POLICY) == (normal, slots)
    request.update(cpus=2, mem_gb=48)
    assert select_box(request, [], [jd_cpu], POLICY) == (jd_cpu, slots[:7])
    request.update(status='active', box='jd-cpu', slot_ids=list(slots[:7]))
    assert reservation_state(jd_cpu, [request], POLICY) == (set(slots[:7]), None)
    assert select_box(lease('small', mem_gb=7), [request], [jd_cpu], POLICY) == (jd_cpu, slots[7:])
    # This can also be an older three-slot reservation made before the override.
    request['slot_ids'] = list(slots[:3])
    assert reservation_state(jd_cpu, [request], POLICY) == (set(slots[:3]), None)
    request['slot_ids'] = [slots[0], slots[0]]
    assert reservation_state(jd_cpu, [request], POLICY)[1] is not None


def test_memory_overrides_preserve_source_reservations_in_cross_box_caps():
    slots = tuple(f'{i},{i+8}' for i in range(8))
    jd_cpu = Box('jd-cpu', 'jd-cpu', slots, policy_overrides={'mem_gb_per_slot': 7})
    memory = Box('memory', 'memory', slots, policy_overrides={'mem_gb_per_slot': 32})
    occupied = lease('busy', owner='same', team='a', cpus=2, mem_gb=48,
                     status='active', box='normal', slot_ids=list(slots[:3]))
    request = lease('request', owner='same', team='a', mem_gb=28)
    # Source uses three slots, target needs four: seven fits the session cap.
    assert select_box(request, [occupied], [jd_cpu], POLICY) == (jd_cpu, slots[:4])
    occupied.update(box='jd-cpu', slot_ids=list(slots[:7]))
    request['mem_gb'] = 64  # two target slots plus seven source slots exceeds eight
    assert select_box(request, [occupied], [memory], POLICY) is None
    request['owner'] = 'different'
    other = lease('other', team='b')
    policy = replace(POLICY, max_slots_per_team=8)
    rows = [occupied, request, other]
    assert limit_reason(request, rows, policy, [memory], box=memory) == 'soft_team'
    assert select_box(request, rows, [memory], policy) is None


def test_recorded_reservations_survive_memory_override_changes():
    slots = tuple(f'{i},{i+8}' for i in range(8))
    active = lease('busy', status='active', box='box', mem_gb=48, slot_ids=list(slots[:3]))
    for memory in (7, 16, 32):
        box = Box('box', 'box', slots, policy_overrides={'mem_gb_per_slot': memory})
        assert reservation_state(box, [active], POLICY) == (set(slots[:3]), None)
        request = lease('new', mem_gb=memory)
        assert select_box(request, [active], [box], POLICY) == (box, slots[3:4])
        assert active['slot_ids'] == list(slots[:3])
    overlapping = lease('overlap', status='granting', box='box', slot_ids=[slots[2]])
    assert reservation_state(box, [active, overlapping], POLICY)[1] is not None


def test_missing_slot_claim_uses_recorded_cpuset_or_conservative_hold():
    policy = Policy(2, 16, 4, 4, 4)
    target = Box('target', 'target', BOX.slots, policy_overrides={'mem_gb_per_slot': 32})
    occupied = lease('busy', owner='same', team='a', mem_gb=28, status='active', box='source',
                     slot_ids=None, cpuset='0,8,1,9,2,10,3,11')
    request = lease('new', owner='same', team='a')
    assert select_box(request, [occupied], [target], policy) is None
    request['owner'] = 'different'
    other = lease('other', team='b')
    assert limit_reason(request, [occupied, request, other], policy, [target], box=target) == 'soft_team'
    request['owner'] = 'same'
    occupied['cpuset'] = '0,8,1,9,2,10'
    assert select_box(request, [occupied], [target], policy) == (target, target.slots[:1])
    occupied.update(cpus=8, cpuset='0,8')  # too narrow to be a valid grant-time claim
    assert select_box(request, [occupied], [target], policy) is None
    occupied['cpus'] = 2
    for cpuset in (None, 'bad', '0,0', '0', '-1,8'):
        occupied['cpuset'] = cpuset
        assert select_box(request, [occupied], [target], policy) is None


def test_a_reserved_pair_with_a_live_lease_neither_quarantines_nor_is_granted():
    """EP-cell (12-08): reserving a busy pair must not quarantine the box or hand the pair out."""
    # Reserve the FIRST pair, so a placement that ignored the reservation would pick it.
    held = replace(BOX, reserved_slots=frozenset({"0,8"}), reserved_note="x12 row 14")
    existing = [lease("on-reserved", status="active", box="lane", slot_ids=["0,8"])]
    # The live lease still matches the slot map: no quarantine.
    assert reservation_state(held, existing, POLICY)[1] is None
    # Other pairs still place; the reserved one never does, busy or not.
    assert select_box(lease("one"), existing, [held], POLICY) == (held, ("1,9",))
    assert select_box(lease("three", cpus=6), existing, [held], POLICY) == (held, ("1,9", "2,10", "3,11"))
    assert select_box(lease("four", cpus=8), existing, [held], POLICY) is None
    # Once the lease leaves, the pair stays out of placement while reserved.
    assert select_box(lease("one"), [], [held], POLICY) == (held, ("1,9",))
    assert select_box(lease("four", cpus=8), [], [held], POLICY) is None


def test_a_box_whose_every_pair_is_reserved_admits_nothing():
    held = replace(BOX, reserved_slots=frozenset(BOX.slots))
    assert held.grantable_slots == ()
    assert select_box(lease("any"), [], [held], POLICY) is None
    other = Box("other", "other", BOX.slots)
    assert select_box(lease("any"), [], [held, other], POLICY) == (other, ("0,8",))


# --- #65(b) burst precedence (CM d13195d4), #59 stop_at placement ---

from dispatch.compute_scheduler import box_admits, burst_eligible, earliest_fit_box, stop_at_blocks  # noqa: E402


def burst(ident, **overrides):
    return lease(ident, **{'class': 'burst', 'duration_seconds': 900, 'cpus': 2, 'mem_gb': 4, **overrides})


def test_burst_eligible_is_class_duration_cpus_and_memory_only():
    assert burst_eligible(burst('b'))
    assert not burst_eligible(burst('long', **{'class': 'long'}))
    assert not burst_eligible(burst('901s', duration_seconds=901))
    assert not burst_eligible(burst('3cpu', cpus=3))
    assert not burst_eligible(burst('5g', mem_gb=5))
    assert not burst_eligible(burst('purpose', purpose='burst', mem_gb=16))  # purpose text never gates


def test_burst_goes_first_only_within_its_priority():
    rows = [lease('n_old', created_at=NOW - timedelta(hours=1)),
            burst('b_new', created_at=NOW),
            lease('gate', priority='v221-gate', created_at=NOW + timedelta(hours=1)),
            burst('low_b', priority='low', created_at=NOW - timedelta(hours=2))]
    assert [r['id'] for r in queue_order(rows)] == ['gate', 'b_new', 'n_old', 'low_b']


def test_stop_at_blocks_placement_that_would_outlive_the_box():
    now = datetime.now(timezone.utc)
    stopping = replace(BOX, stop_at=now + timedelta(minutes=20))
    assert stop_at_blocks(lease('long', duration_seconds=1800), stopping, now)
    assert not stop_at_blocks(lease('short', duration_seconds=600), stopping, now)
    assert not stop_at_blocks(lease('any', duration_seconds=10 ** 6), BOX, now)
    assert not box_admits(lease('long', duration_seconds=1800), stopping, POLICY)
    assert box_admits(lease('short', duration_seconds=600), stopping, POLICY)
    assert select_box(lease('long', duration_seconds=1800), [], [stopping], POLICY) is None
    assert earliest_fit_box(lease('long', duration_seconds=1800), [], [stopping], POLICY) is None


def test_earliest_fit_judges_stop_at_from_the_projected_start():
    # Review-Rotate-8 (Swarm-Coord 3288136b): box A stops in 20 min and frees in 10;
    # a 15-min head fits now on B but would end past A's stop if it waited for A.
    now = datetime.now(timezone.utc)
    a = Box('a', 'a', ('0,8',), stop_at=now + timedelta(minutes=20))
    b = Box('b', 'b', ('0,8',))
    busy_a = lease('busy_a', status='active', box='a', slot_ids=['0,8'], expires_at=now + timedelta(minutes=10))
    busy_b = lease('busy_b', status='active', box='b', slot_ids=['0,8'], expires_at=now + timedelta(minutes=30))
    head = lease('head', duration_seconds=900)
    assert box_admits(head, a, POLICY)  # placing it now would fit
    assert earliest_fit_box(head, [busy_a, busy_b], [a, b], POLICY) == b
    short = lease('short', duration_seconds=300)
    assert earliest_fit_box(short, [busy_a, busy_b], [a, b], POLICY) == a


def test_a_booked_box_only_takes_leases_that_end_before_the_booking():
    # #79 (EP 12-12 1950b206): TV's 6-slot d7 window booked for 19:18Z was delayed when
    # normal leases granted at 19:11 / 19:16Z ran past its start.
    from dispatch.compute_scheduler import booking_conflict
    now = datetime.now(timezone.utc)
    d7 = Box('d7', 'd7', ("0,8", "1,9", "2,10", "3,11"))
    booking = lease('tv', cpus=8, mem_gb=64, status='queued', boxes=['d7'],
                    start_after=now + timedelta(minutes=10), duration_seconds=14400)
    long_one = lease('long', duration_seconds=1200)
    short_one = lease('short', duration_seconds=300)
    assert booking_conflict(long_one, d7, [booking, long_one], POLICY, now) == 'tv'
    assert booking_conflict(short_one, d7, [booking, short_one], POLICY, now) is None
    # Another box is never held by it.
    other = Box('d6', 'd6', d7.slots)
    assert booking_conflict(long_one, other, [booking, long_one], POLICY, now) is None
    # A booking that may go to several boxes, or with no box, holds none.
    for boxes in (['d7', 'd6'], None):
        loose = dict(booking, boxes=boxes)
        assert booking_conflict(long_one, d7, [loose, long_one], POLICY, now) is None
    # Spare room at the start: a 2-slot booking leaves room for a 1-slot overlap.
    small = dict(booking, cpus=4, mem_gb=32)
    assert booking_conflict(long_one, d7, [small, long_one], POLICY, now) is None
    # ...unless running leases still hold that room at the start.
    running = lease('run', status='active', box='d7', slot_ids=['0,8', '1,9'],
                    expires_at=now + timedelta(hours=1))
    assert booking_conflict(long_one, d7, [small, running, long_one], POLICY, now) == 'tv'
    gone_by_then = dict(running, expires_at=now + timedelta(minutes=5))
    assert booking_conflict(long_one, d7, [small, gone_by_then, long_one], POLICY, now) is None
    # Once due, it is an ordinary queued request and holds nothing ahead.
    due = dict(booking, start_after=now - timedelta(seconds=1))
    assert booking_conflict(long_one, d7, [due, long_one], POLICY, now) is None
    # The booking never blocks itself.
    assert booking_conflict(booking, d7, [booking], POLICY, now) is None


def test_a_future_booking_of_another_team_does_not_bind_the_team_soft_cap():
    """#98 (12-14 16:06Z): Ingest-Lead-370's 17:30Z booking capped another team's six
    waiters with jd and d8 idle. Not-yet-started requests are not waiting yet."""
    policy = replace(POLICY, max_slots_per_team=1)
    running = lease("run", team="t", status="active", box="lane", slot_ids=["0,8"])
    mine = lease("mine", team="t")
    later = lease("later", team="u", start_after=NOW+timedelta(hours=1))
    assert limit_reason(mine, [running, mine, later], policy, [BOX], now=NOW) is None
    due = dict(later, start_after=NOW-timedelta(seconds=1))
    assert limit_reason(mine, [running, mine, due], policy, [BOX], now=NOW) == 'soft_team'
    plain = dict(later, start_after=None)
    assert limit_reason(mine, [running, mine, plain], policy, [BOX], now=NOW) == 'soft_team'
    # With no other team waiting at all, the cap never binds (work-conserving).
    assert limit_reason(mine, [running, mine], policy, [BOX], now=NOW) is None


def test_request_eta_skips_a_box_that_still_needs_a_justification():
    """Review 046ef3b5 (Swarm-Coord, lease 4ee84084): near caps leases at 1 slot, so a
    2-slot request without a justification is admissible only on far."""
    from dispatch.compute_scheduler import request_eta
    policy = Policy(2, 16, 4, 2, 8)
    near = Box("near", "near", ("0,8", "1,9"), policy_overrides={"max_slots_per_lease": 1})
    far = Box("far", "far", ("2,10", "3,11"))
    rows = [lease("on-near", status="active", box="near", expires_at=NOW+timedelta(minutes=5)),
            lease("on-far", status="active", box="far", expires_at=NOW+timedelta(minutes=50))]
    bare = lease("wide", cpus=4, mem_gb=16, duration_seconds=300)
    assert select_box(bare, [], [near, far], policy) == (far, ("2,10", "3,11"))
    assert request_eta(bare, rows, [near, far], policy, NOW) == NOW+timedelta(minutes=50)
    justified = dict(bare, justification="two-slot run, EP ok")
    assert request_eta(justified, rows, [near, far], policy, NOW) == NOW+timedelta(minutes=5)


def test_select_box_without_busy_is_first_fit():
    first, second = Box('first', 'f', ('0,8', '1,9')), Box('second', 's', ('2,10', '3,11', '4,12', '5,13'))
    assert select_box(lease('r'), [], [first, second], POLICY) == (first, ('0,8',))


def test_select_box_with_busy_prefers_the_box_with_fewest_actions():
    """#118: the executor runs one node action per box, so an idle box starts the grant first."""
    first, second = Box('first', 'f', ('0,8', '1,9')), Box('second', 's', ('2,10', '3,11'))
    assert select_box(lease('r'), [], [first, second], POLICY, busy={'first': 1}) == (second, ('2,10',))
    assert select_box(lease('r'), [], [first, second], POLICY, busy={'first': 1, 'second': 2}) == (first, ('0,8',))


def test_select_box_with_busy_breaks_ties_by_order_to_keep_packing():
    """#118: equal action counts keep first fit, so a later whole-box request still finds room."""
    small, big = Box('small', 's', ('0,8', '1,9')), Box('big', 'b', ('2,10', '3,11', '4,12'))
    assert select_box(lease('r'), [], [small, big], POLICY, busy={}) == (small, ('0,8',))
    assert select_box(lease('r'), [], [small, big], POLICY, busy={'small': 0, 'big': 0}) == (small, ('0,8',))


def test_select_box_with_busy_never_picks_a_box_that_does_not_fit():
    full, idle = Box('full', 'f', ('0,8',)), Box('idle', 'i', ('1,9',))
    taken = [lease('x', status='active', box='idle', slot_ids=['1,9'])]
    assert select_box(lease('r'), taken, [full, idle], POLICY, busy={'full': 5}) == (full, ('0,8',))
    assert select_box(lease('r', cpus=4), taken, [full, idle], POLICY, busy={}) is None
