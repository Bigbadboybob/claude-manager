"""Pure scheduling decisions for the compute lease pool.

All resource claims (including claims being granted or released) must be read
and written under the same database advisory lock by the caller. In particular,
absence of a confirmed node release is never treated as free capacity.
"""
from dataclasses import dataclass, field, replace
from datetime import UTC, datetime, timedelta
import logging
from typing import Mapping, Sequence

PRIORITIES = {"v221-gate": 0, "normal": 1, "low": 2}
# Burst precedence (#65 part b): small, short burst-class requests. Checked from
# the request fields only; the free-text purpose never gates anything.
BURST_MAX_SECONDS = 900
BURST_MAX_CPUS = 2
BURST_MAX_MEM_GB = 4
OCCUPYING = frozenset({"granting", "active", "releasing"})
logger = logging.getLogger('cm.compute.scheduler')
_logged_quarantines: dict[str, set[str]] = {}


@dataclass(frozen=True)
class Box:
    name: str
    ssh_target: str
    slots: tuple[str, ...]
    configured_enabled: bool = True
    run_argv: tuple[str, ...] | None = None
    policy_overrides: Mapping[str, int] = field(default_factory=dict)
    # Pairs held out of placement (e.g. for a release row running outside the
    # pool). They stay in `slots`, so a lease already on one still matches the
    # slot map and the box is not quarantined; the scheduler just never grants
    # them, and a lease on one cannot extend.
    reserved_slots: frozenset[str] = frozenset()
    reserved_note: str = ''
    # Set when this box's own pool entry is invalid: the box is kept (so leases
    # on it still resolve and drain) but never placed on. See api settings().
    config_error: str = ''
    # Optional hard stop of the box's VM (pool entry "stop_at", UTC). No extension may
    # carry a lease on this box past it (EP 12-09, regen2b 23:30Z).
    stop_at: datetime | None = None

    @property
    def grantable_slots(self) -> tuple[str, ...]:
        return tuple(slot for slot in self.slots if slot not in self.reserved_slots)


@dataclass(frozen=True)
class Policy:
    cpus_per_slot: int
    mem_gb_per_slot: int
    max_slots_per_session: int
    max_slots_per_lease: int
    max_slots_per_team: int
    burst_max_seconds: int | None = None
    long_max_seconds: int | None = None


def effective_policy(policy: Policy, box: Box) -> Policy:
    return replace(policy, **box.policy_overrides)


def scheduling_policy(policy: Policy, boxes: Sequence[Box]) -> Policy:
    # Without overrides, preserve admission-time duration checks for queued
    # work even if the operator later lowers a global class maximum.
    return policy if any(box.policy_overrides for box in boxes) else replace(
        policy, burst_max_seconds=None, long_max_seconds=None)


def duration_exceeded(lease: Mapping, policy: Policy) -> bool:
    lease_class = lease.get('class', lease.get('lease_class'))
    maximum = {'burst': policy.burst_max_seconds, 'long': policy.long_max_seconds}.get(lease_class)
    return maximum is not None and lease.get('duration_seconds', lease.get('duration', 0)) > maximum


def slots_needed(lease: Mapping, policy: Policy) -> int:
    cpus = lease["cpus"]
    if not isinstance(cpus, int) or isinstance(cpus, bool) or cpus <= 0:
        raise ValueError("cpus must be a positive integer")
    if policy.cpus_per_slot <= 0:
        raise ValueError("cpus_per_slot must be positive")
    mem = lease["mem_gb"]
    if not isinstance(mem, int) or isinstance(mem, bool) or mem <= 0:
        raise ValueError("mem_gb must be a positive integer")
    if policy.mem_gb_per_slot <= 0:
        raise ValueError("mem_gb_per_slot must be positive")
    return max((cpus + policy.cpus_per_slot - 1) // policy.cpus_per_slot,
               (mem + policy.mem_gb_per_slot - 1) // policy.mem_gb_per_slot)


def burst_eligible(lease: Mapping) -> bool:
    """#65: burst class, at most 900 s, 2 CPUs and 4 GB."""
    duration = lease.get('duration_seconds', lease.get('duration', 0))
    return (lease.get('class', lease.get('lease_class')) == 'burst'
            and isinstance(duration, int) and 0 < duration <= BURST_MAX_SECONDS
            and isinstance(lease.get('cpus'), int) and lease['cpus'] <= BURST_MAX_CPUS
            and isinstance(lease.get('mem_gb'), int) and lease['mem_gb'] <= BURST_MAX_MEM_GB)


def queue_order(leases: Sequence[Mapping]) -> list[Mapping]:
    # Burst-eligible requests go ahead of others at EQUAL priority only (#65).
    return sorted((x for x in leases if x["status"] == "queued"),
                  key=lambda x: (PRIORITIES[x["priority"]], not burst_eligible(x), x["created_at"], str(x["id"])))


def stop_at_blocks(lease: Mapping, box: Box, now: datetime | None = None) -> bool:
    """#59: never place a lease that would outlive its box's hard stop."""
    if box.stop_at is None:
        return False
    duration = lease.get('duration_seconds', lease.get('duration', 0)) or 0
    now = now or datetime.now(UTC)
    return now.timestamp() + duration > box.stop_at.timestamp()


def session_cap_blocked(lease: Mapping, leases: Sequence[Mapping], policy: Policy) -> bool:
    # EP-V221-CAP-EXEMPT-1211 (#57): gate work is not held by the per-session cap.
    if lease.get('priority') == 'v221-gate':
        return False
    occupied = (x for x in leases if x['status'] in OCCUPYING and x['owner'] == lease['owner'])
    return sum(_occupied_slots(x, policy) for x in occupied) + slots_needed(lease, policy) > policy.max_slots_per_session


def _occupied_slots(lease: Mapping, policy: Policy) -> int:
    # Reservations retain their source box's slot count even when the target
    # box uses a different memory size per slot. A legacy missing slot list
    # can still have an immutable CPU binding; never size it with target memory.
    if lease.get('slot_ids'):
        return len(lease['slot_ids'])
    cpuset = lease.get('cpuset')
    if isinstance(cpuset, str):
        try:
            cpus = [int(cpu) for cpu in cpuset.split(',')]
        except ValueError:
            pass
        else:
            if (all(cpu >= 0 for cpu in cpus) and len(cpus) >= lease['cpus'] and len(set(cpus)) == len(cpus)
                    and len(cpus) % policy.cpus_per_slot == 0):
                return len(cpus) // policy.cpus_per_slot
    # Unknown occupying claims retain enough capacity to block another grant
    # for their owner/team until reconciliation establishes the reservation.
    return max(policy.max_slots_per_session, policy.max_slots_per_team)


def justification_missing(lease: Mapping, policy: Policy) -> bool:
    return slots_needed(lease, policy) > policy.max_slots_per_lease and not str(lease.get('justification') or '').strip()


def box_admits(lease: Mapping, box: Box, policy: Policy, *, check_justification: bool = True) -> bool:
    effective = effective_policy(policy, box)
    count = slots_needed(lease, effective)
    return (not lease.get('iteration_affinity_box') or lease['iteration_affinity_box'] == box.name) and (
        not stop_at_blocks(lease, box) and
        count <= len(box.grantable_slots) and count <= effective.max_slots_per_session and
        not duration_exceeded(lease, effective) and
        (not check_justification or not justification_missing(lease, effective)))


def limit_reason(lease: Mapping, leases: Sequence[Mapping], policy: Policy,
                 enabled_boxes: Sequence[Box], *, box: Box | None = None,
                 now: datetime | None = None) -> str | None:
    """Distinguish the team soft cap from limits that must retain queue order."""
    effective = effective_policy(policy, box) if box else policy
    count = slots_needed(lease, effective)
    if justification_missing(lease, effective):
        return 'justification'
    occupied = [x for x in leases if x["status"] in OCCUPYING]
    if session_cap_blocked(lease, leases, effective):
        return 'session_cap'
    team = lease.get("team")
    now = now or datetime.now(UTC)
    # #98: a booking whose start_after is still ahead is not waiting yet; counting it
    # held 3 slots idle on 12-14 (another team's 17:30Z booking capped this team at 16:06Z).
    other_waiters = team and any(x["status"] == "queued" and x.get("team") != team and
        not (x.get("start_after") and x["start_after"] > now) and
        any(candidate.configured_enabled and box_admits(x, candidate, policy) and
            not session_cap_blocked(x, leases, effective_policy(policy, candidate))
            for candidate in enabled_boxes)
        for x in leases)
    # Gate work bypasses the team soft cap and (EP-V221-CAP-EXEMPT-1211) the session cap.
    if (lease.get('priority') != 'v221-gate' and other_waiters and
            sum(_occupied_slots(x, effective) for x in occupied if x.get("team") == team) + count > effective.max_slots_per_team):
        return 'soft_team'
    return None


def reservation_state(box: Box, leases: Sequence[Mapping], policy: Policy) -> tuple[set[str], str | None]:
    used: set[str] = set()
    for current in leases:
        if current['status'] in OCCUPYING and current.get('box') == box.name:
            reservation = current.get('slot_ids')
            if (not reservation
                    or len(set(reservation)) != len(reservation)
                    or not set(reservation).issubset(set(box.slots)) or used.intersection(reservation)):
                return used, f"reservation {current.get('id')} does not match configured slots"
            used.update(reservation)
    return used, None


def select_box(lease: Mapping, leases: Sequence[Mapping], boxes: Sequence[Box],
               policy: Policy, *, enabled_boxes: Sequence[Box] | None = None,
               now: datetime | None = None,
               busy: Mapping[str, int] | None = None) -> tuple[Box, tuple[str, ...]] | None:
    """Find capacity without oversubscription. Slot lists are disjoint CPU sets.

    Without `busy` the first fitting box in `boxes` order wins (first fit).
    #118: with `busy` (unfinished node actions per box name, including grants
    decided earlier in the same scheduling pass), every fitting box is
    considered and the one with the fewest actions wins, then `boxes` order.
    The executor runs one node action per box at a time, so this spreads a
    burst of grants across boxes instead of queueing them behind one box.
    Ties keep first-fit packing on purpose: preferring the emptiest box would
    scatter small leases over the big boxes and leave no room for a later
    whole-box request.
    """
    best = None
    for index, box in enumerate(boxes):
        if not box_admits(lease, box, policy) or limit_reason(
                lease, leases, policy, boxes if enabled_boxes is None else enabled_boxes, box=box, now=now):
            continue
        count = slots_needed(lease, effective_policy(policy, box))
        used, reason = reservation_state(box, leases, policy)
        if reason:
            seen = _logged_quarantines.setdefault(box.name, set())
            if reason not in seen:
                logger.error('skipping box %s: %s', box.name, reason)
                seen.add(reason)
            continue
        _logged_quarantines.pop(box.name, None)
        free = tuple(slot for slot in box.grantable_slots if slot not in used)
        if len(free) >= count:
            if busy is None:
                return box, free[:count]
            key = (busy.get(box.name, 0), index)
            if best is None or key < best[0]:
                best = (key, box, free[:count])
    return (best[1], best[2]) if best else None


def booking_conflict(lease: Mapping, box: Box, leases: Sequence[Mapping], policy: Policy,
                     now: datetime) -> str | None:
    """#79 (EP 12-12 1950b206): a box booked ahead keeps its slots for the booking.

    A booking is a queued request with a future `start_after` that names exactly
    one box (`boxes=[box]`). Until then it holds nothing, so placing `lease` on
    that box is allowed only if `lease` ends by the booking's start, or if the
    box would still have the booking's slots free at that start with `lease` on
    it. Otherwise this returns the id of the booking it would delay.
    Leases without an expiry are counted as still running at the start.
    """
    end = now + timedelta(seconds=lease['duration_seconds'])
    for booking in leases:
        if booking is lease or booking.get('id') == lease.get('id') or booking['status'] != 'queued':
            continue
        start = booking.get('start_after')
        if not start or start <= now or list(booking.get('boxes') or ()) != [box.name]:
            continue
        if end <= start:
            continue
        box_policy = effective_policy(policy, box)
        grantable = set(box.grantable_slots)
        still_used = sum(len(grantable.intersection(x.get('slot_ids') or ()))
                         for x in leases if x['status'] in OCCUPYING and x.get('box') == box.name
                         and (x.get('expires_at') is None or x['expires_at'] > start))
        free_at_start = len(grantable) - still_used - slots_needed(lease, box_policy)
        if free_at_start < slots_needed(booking, box_policy):
            return booking.get('id')
    return None


def earliest_fit_box(lease: Mapping, leases: Sequence[Mapping], boxes: Sequence[Box],
                     policy: Policy) -> Box | None:
    """The box on which `lease` can be placed soonest, from current lease expiries.

    EP-LEASE-BACKFILL-1208: a request that cannot be placed now holds only this
    box, so smaller later requests may still use the others. Leases without an
    expiry never free their slots here; a box with a configuration fault is skipped.
    """
    best: tuple[tuple, Box] | None = None
    for box in boxes:
        used, reason = reservation_state(box, leases, policy)
        if reason:
            continue
        grantable = set(box.grantable_slots)
        need = slots_needed(lease, effective_policy(policy, box)) - len(grantable - used)
        when = None
        if need <= 0:
            when = datetime.min
        else:
            freeing = sorted((x['expires_at'], len(grantable.intersection(x.get('slot_ids') or ())))
                             for x in leases if x['status'] in OCCUPYING and x.get('box') == box.name
                             and x.get('expires_at') is not None)
            for expires, slots in freeing:
                need -= slots
                if need <= 0:
                    when = expires.astimezone(UTC).replace(tzinfo=None) if expires.tzinfo else expires
                    break
        if when is None:
            continue
        # #59: judge the stop against the projected start, not now (Review-Rotate-8).
        if stop_at_blocks(lease, box, None if when == datetime.min else when.replace(tzinfo=UTC)):
            continue
        key = (when, box.name)
        if best is None or key < best[0]:
            best = (key, box)
    return best[1] if best else None


def queue_eta(leases: Sequence[Mapping], now: datetime) -> datetime | None:
    """Return a conservative earliest possible change, not a promised start."""
    expiries = [x["expires_at"] for x in leases
                if x["status"] == "active" and x.get("expires_at") and x["expires_at"] > now]
    return min(expiries) if expiries else None


def request_eta(lease: Mapping, leases: Sequence[Mapping], boxes: Sequence[Box], policy: Policy,
                now: datetime) -> datetime | None:
    """Earliest end of an active lease on one of ``boxes`` after which ``lease`` could
    start there (#97). Still a capacity change, not a promised start.

    ``boxes`` are the request's placement candidates: enabled boxes after its
    named-box list and effective pin (the caller applies the affinity fallback).
    A box whose stop_at the request would outlive if it started at that expiry,
    or that can never admit it, does not count. None if no expiry qualifies."""
    by_name = {box.name: box for box in boxes}
    best = None
    for other in leases:
        expires = other.get("expires_at")
        box = by_name.get(other.get("box"))
        if other["status"] != "active" or not expires or expires <= now or box is None:
            continue
        if stop_at_blocks(lease, box, expires):
            continue
        if not box_admits(lease, replace(box, stop_at=None), policy):
            continue
        if best is None or expires < best:
            best = expires
    return best
