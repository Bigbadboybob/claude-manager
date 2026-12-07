"""Self-notifying async session monitors (S2 of the proper-async-wait
branch — the push counterpart to the blocking `wait_*` family).

An agent that spawns or prompts a worker shouldn't park inside a
blocking MCP call. `register_monitor` starts a background asyncio task
IN THE MCP SERVER PROCESS — which lives exactly as long as the calling
session, so monitor lifetime matches caller lifetime — that watches the
target sessions via `_monitor_sessions`, and on completion delivers a
`[cm-monitor <id>]` message back into the CALLER's own session via
the shared native notification queue.

Termination discipline (`until`):
  - "turn_end" (default) — the watch completes on the next completed
    turn, exit, or eviction; shells complete on PTY quiet or exit,
    without an assistant reply, regardless of transcript edge settings;
  - "final" — only an exit or the agent's own `report_done` counts.
    Interim turn ends re-arm the watch instead of firing it, which is
    Shells refuse final watches. This makes a monitor safe to arm on a worker that pauses mid-task or
    ends a turn with background subagents still running.

Delivery discipline:
  - publish to the shared durable native notification queue;
  - Claude's own-child socket / Codex's owned app-server choose a safe checkpoint;
  - an observed inbound marker is distinct from submission or a message read;
  - no automatic replay of uncertain submissions and no terminal fallback;
  - retained results remain available through list_monitors.

FastMCP-free (like `monitor.py`) so it stays importable from the
`cm-wait` CLI's dependency footprint and trivially unit-testable.
"""

from __future__ import annotations

import asyncio
import os
import secrets
import sys
import time

from mcp_server import control_client, monitor_state
from mcp_server.session_kind import is_shell, shell_refusal
from mcp_server.launch_confirmation import await_launch_confirmation
from mcp_server.monitor import (
    UnsupportedMonitorEngine,
    monitor_admission,
    _monitor_sessions,
    baseline_for,
    engine_state,
    engine_turn_complete,
    report_anchor_for,
    transcript_turn_complete,
)

# ── Tunables ──────────────────────────────────────────────────────────

# Default watch budget. Generous — a worker turn can legitimately run
# very long; the monitor delivers a timed_out notification either way.
DEFAULT_TIMEOUT_S = 1800.0

# Bounded wait for positive native transcript receipt. The durable notice
# remains available after this wait, including an MCP reconnect. No resend.
VERIFY_WINDOW_S = 45.0

# Backstop against runaway registration loops.
MAX_ACTIVE_MONITORS = 32

# Truncation for each watched session's last message in the fire text.
_LAST_MESSAGE_CHARS = 700

# Per-session monitor inboxes, drained by the cm Stop hook
# (mcp_server/hooks/cm_stop_hook.py) at turn boundaries. Host-local by
# construction: the MCP server runs as a child of the caller session on
# the same host as the hook.
INBOX_ROOT = os.path.expanduser("~/.cm/inbox")

# monitor_id -> record. Records outlive task completion (they hold the
# result for `list_monitors` pickup); bounded because registration
# rejects past MAX_ACTIVE_MONITORS and completed records are pruned
# FIFO past twice that.
_MONITORS: dict[str, dict] = {}


class RegistrationError(Exception):
    """Monitor could not be registered; .code is machine-readable."""

    def __init__(self, code: str, message: str):
        super().__init__(message)
        self.code = code


def _self_uid() -> str:
    return os.environ.get("CM_TUI_SESSION_ID", "").strip()


def _log(msg: str) -> None:
    print(f"cm-monitor: {msg}", file=sys.stderr, flush=True)


def persist_state() -> None:
    """Publish all current monitors before claiming completion or delivering."""
    for record in _MONITORS.values():
        _refresh_delivery(record)
    monitor_state.publish(_MONITORS)


def _persist_best_effort() -> None:
    try:
        persist_state()
    except (OSError, TypeError, ValueError) as exc:
        _log(f"durable monitor state unavailable ({type(exc).__name__}); drain remains blocked")


def _active_monitors() -> list[dict]:
    return [m for m in _MONITORS.values() if m["state"] == "watching"]


def _prune_finished() -> None:
    done = [k for k, m in _MONITORS.items()
            if m["state"] not in ("watching", "fired")
            and (m.get("task") is None or m["task"].done())]
    excess = len(done) - MAX_ACTIVE_MONITORS * 2
    for k in done[:max(0, excess)]:
        _MONITORS.pop(k, None)


def _capture_baseline(uid: str, *, until: str = "turn_end") -> tuple[dict | None, bool, float | None]:
    """One resolve of `uid` at ARM time. Returns (baseline-or-None,
    currently_at_prompt, report_anchor-or-None).

    Runs synchronously on the event loop by design: the baseline must
    be captured BEFORE a just-sent prompt can start its turn (the
    daemon's PTY delivery gives ~4s of runway; registration follows the
    send within milliseconds), or a fast worker could complete the new
    turn before an async capture ran and the edge would never fire. The
    resolve also authorizes the watch; failure refuses registration."""
    try:
        resolved = control_client.call(
            "resolve_authorized_session", {"session_uid": uid}
        )
    except control_client.ControlError as exc:
        raise RegistrationError(exc.code, f"cannot monitor {uid}: {exc.message}") from exc
    except control_client.TransportError as exc:
        raise RegistrationError("unavailable", f"cannot authorize monitor for {uid}: {exc}") from exc
    if is_shell(resolved):
        if until == "final":
            raise RegistrationError("agent_only", shell_refusal("monitor_sessions(until=final)")["message"])
        return None, False, None
    state = resolved.get("state", "pending")
    idle = bool(resolved.get("idle", False))
    engine = resolved.get("engine", "claude-code")
    if engine not in {"claude", "claude-code", "codex", "bash", "antigravity"}:
        raise RegistrationError("unsupported_engine", f"{engine} session monitors/waits are not supported in slice 1")
    tpath = resolved.get("transcript_path")
    # A done report that predates the watch is the `already_idle` problem
    # in its `until="final"` form: firing on it would wake the caller with
    # news it already had, so it is anchored (and the caller is TOLD).
    anchor = report_anchor_for(resolved)
    if engine == "antigravity" and engine_state(resolved).get("turn_seq") is None:
        return None, False, anchor
    if engine_state(resolved) is not None:
        return baseline_for(engine, tpath, resolved), bool(engine_turn_complete(resolved)), anchor
    if state != "ready" or not tpath:
        # Starting / transcript-less agent: nothing to anchor an edge
        # on — level behavior, which is right for a fresh spawn (its
        # first completed turn should fire).
        return None, False, anchor
    at_prompt = (
        idle if engine != "claude-code"
        else idle or transcript_turn_complete(engine, tpath)
    )
    return baseline_for(engine, tpath), at_prompt, anchor


def register_monitor(
    session_uids: list[str],
    *,
    mode: str = "any",
    until: str = "turn_end",
    note: str = "",
    timeout_s: float = DEFAULT_TIMEOUT_S,
    source: str = "explicit",
    edge: bool = True,
    launch_receipt: dict | None = None,
    launch_socket_path=None,
    input_delivery_id: str | None = None,
) -> dict:
    """Start a background watch on `session_uids`; returns immediately.

    Two independent axes:

    `mode` — HOW MANY must finish: "any" (fire on the first) or "all".
    `until` — what FINISHED means per session: "turn_end" (the next
        completed turn, the default) or "final" (only an exit or an
        explicit `report_done`; interim turn ends re-arm the watch).
        `until="task_done"` is accepted as a synonym for "final".
        Shells support only turn_end: wait for PTY quiet or exit without
        an assistant reply, regardless of edge settings.

    Because agents reach for the axis they remember, `mode="final"` is
    accepted as sugar for `mode="any", until="final"` — the one-word
    spelling the 2026-08-10 UX note asked for. Conflating them in the
    stored record would be a mistake, though: a fan-out that wants "wake
    me when EVERY worker has reported" is `mode="all", until="final"`,
    which has no single-word spelling.

    `edge=True` (default) arms against the sessions' CURRENT transcript
    state: the monitor fires only when a watched session completes a
    NEW turn (or exits) after registration. An already-idle session
    therefore does not instant-fire its stale last message — it is
    reported in the returned `already_idle` list instead so the caller
    can `read_last_turn` it directly. `edge=False` restores the
    level-triggered behavior (fire on current idleness). Under
    `until="final"` the same protection applies to an already-REPORTED
    session: it comes back in `already_reported` rather than firing.

    Raises RegistrationError when the environment can't support a
    monitor (no caller identity / no event loop / too many monitors).
    Auto-registration callers (`source="auto"`) replace any active
    monitor watching the SAME uid set for a fresh anchor instead of
    stacking duplicates.
    """
    uids = list(dict.fromkeys(session_uids or []))
    if not uids:
        raise RegistrationError("invalid_params", "session_uids is empty")
    if mode == "final":
        mode, until = "any", "final"
    if until == "task_done":
        until = "final"
    if mode not in ("any", "all"):
        raise RegistrationError(
            "invalid_params",
            f"bad mode {mode!r} — expected \"any\", \"all\", or \"final\" "
            "(sugar for mode=\"any\", until=\"final\")",
        )
    if until not in ("turn_end", "final"):
        raise RegistrationError(
            "invalid_params",
            f"bad until {until!r} — expected \"turn_end\" or \"final\"",
        )
    caller = _self_uid()
    if not caller:
        raise RegistrationError(
            "no_caller",
            "CM_TUI_SESSION_ID is not set — cannot deliver a monitor "
            "notification back to this session",
        )
    try:
        loop = asyncio.get_running_loop()
    except RuntimeError:
        raise RegistrationError(
            "no_event_loop", "monitor registration requires a running loop"
        )

    # This batch gate precedes baseline parsing, deduplication/cancellation,
    # persistence and task creation, including final-mode registrations.
    try:
        monitor_admission(uids)
    except UnsupportedMonitorEngine as exc:
        raise RegistrationError("unsupported_engine", str(exc)) from exc

    baselines: dict[str, dict] = {}
    report_anchors: dict[str, float] = {}
    already_idle: list[str] = []
    already_reported: list[str] = []
    for uid in uids:
        baseline, at_prompt, anchor = _capture_baseline(uid, until=until)
        if edge:
            if baseline is not None:
                baselines[uid] = baseline
            if at_prompt:
                already_idle.append(uid)
            if anchor is not None:
                report_anchors[uid] = anchor
                already_reported.append(uid)

    # Auto-registrations dedupe per target set: prompting the same
    # worker again re-anchors the watch rather than stacking a second
    # (stale) monitor that would fire twice.
    if source == "auto":
        for m in _active_monitors():
            if set(m["watching"]) != set(uids):
                continue
            # A launch confirmation is its own delivery obligation. A later
            # input cannot replace the watch that reports its uncertainty.
            if m["source"] == "auto" and m.get("launch_receipt"):
                continue
            # Each accepted input owns an independent receipt; a later send
            # must not cancel the only watch for an earlier uncertainty.
            if m["source"] == "auto" and m.get("input_delivery_id") and input_delivery_id != m["input_delivery_id"]:
                continue
            # Another AUTO watch on the same target is always stale — this
            # new prompt is what the caller is waiting on now — so it is
            # replaced whatever its `until` was. An EXPLICIT watch is only
            # replaced when it wants the same event: an orchestrator that
            # deliberately armed `until="final"` and then sent a nudge
            # still wants to be woken when the worker is DONE, and having
            # the nudge's auto-monitor silently cancel that was the whole
            # "re-arm manually every time" complaint.
            if m["source"] == "auto" or (
                m["mode"] == mode and m.get("until", "turn_end") == until
            ):
                _cancel_record(m)
                m["state"] = "replaced"
                _purge_inbox(m["caller"], m["monitor_id"])

    if len(_active_monitors()) >= MAX_ACTIVE_MONITORS:
        raise RegistrationError(
            "too_many_monitors",
            f"{MAX_ACTIVE_MONITORS} monitors already active — cancel or "
            "let some fire first",
        )

    if source == "auto":
        # A just-prompted worker is EXPECTED to still be at its prompt
        # (the PTY delivery has seconds of runway) — reporting it as
        # already-idle on every send_input would be misleading noise.
        # The edge baseline is what actually matters, and it's captured.
        already_idle = []
        # Same for a stale report: the prompt we just sent supersedes it
        # daemon-side (input after a report clears it), so naming it here
        # would describe a fact that is already gone. The ANCHOR stays —
        # if the send raced the clear, the anchor is what keeps the old
        # report from firing this watch.
        already_reported = []

    monitor_id = f"mon-{secrets.token_hex(3)}"
    record = {
        "monitor_id": monitor_id,
        "watching": uids,
        "mode": mode,
        "until": until,
        "note": note,
        "source": source,
        "caller": caller,
        "state": "watching",
        "created_at": time.time(),
        # Absolute, so a successor resuming the watch keeps the same budget.
        "deadline_at": time.time() + max(1.0, min(timeout_s, 86400.0)),
        "result": None,
        "delivered": None,
        "baselines": baselines,
        "report_anchors": report_anchors,
        "launch_receipt": launch_receipt,
        "launch_socket_path": launch_socket_path,
        "input_delivery_id": input_delivery_id,
        "task": None,
    }
    _MONITORS[monitor_id] = record
    try:
        persist_state()
    except (OSError, TypeError, ValueError) as exc:
        _MONITORS.pop(monitor_id, None)
        raise RegistrationError("tracking_failed", "Could not persist the monitor obligation; no watch or notification was started.") from exc
    record["task"] = loop.create_task(
        _run_monitor(record, timeout_s=timeout_s),
        name=f"cm-monitor-{monitor_id}",
    )
    _prune_finished()
    plural = len(uids) > 1
    if until == "final":
        trigger = (
            f"When the watched session{'s have' if plural else ' has'} "
            "EXITED or called report_done"
        )
    else:
        trigger = (
            f"When the watched session{'s finish' if plural else ' finishes'} "
            "the turn"
        )
    async_note = (
        f"Async monitor {monitor_id} registered. {trigger}, a "
        f"'[cm-monitor {monitor_id}]' message will be delivered into YOUR "
        "session through its native connection (inspect notification_status). "
        "END YOUR TURN instead of polling — do not "
        "sit in wait_* calls or read_session_output loops."
    )
    if until == "final":
        async_note += (
            " Interim turn ends will NOT wake you: the watch re-arms past "
            "each one and counts them, so a worker that pauses mid-task "
            "(or ends a turn with background work still running) stays "
            "quiet until it is genuinely finished."
        )
        if already_reported:
            async_note += (
                f" NOTE: {', '.join(already_reported)} ALREADY reported "
                "done BEFORE this watch was armed, so that report will not "
                "fire it — read them now with read_last_turn. The watch "
                "stays armed for a fresh report or an exit."
            )
    elif already_idle:
        async_note += (
            f" NOTE: {', '.join(already_idle)} "
            f"{'are' if len(already_idle) > 1 else 'is'} ALREADY at the "
            "prompt — the monitor is edge-triggered and fires only when "
            "a NEW turn completes, so it will stay quiet until then. If "
            "you wanted the current output, call read_last_turn instead "
            "of re-arming monitors."
        )
    return {
        "monitor_id": monitor_id,
        "watching": uids,
        "mode": mode,
        "until": until,
        "already_idle": already_idle,
        "already_reported": already_reported,
        "async_note": async_note,
    }


async def _watch_input_receipt(uid: str, delivery_id: str) -> dict:
    """Watch the sender's durable receipt across a brain reconnect."""
    while True:
        try:
            receipt = await asyncio.to_thread(control_client.call, "session.input_receipt", {
                "session_uid": uid, "delivery_id": delivery_id,
            }, timeout=2.0)
            if receipt.get("status") in ("uncertain", "written", "not_sent"):
                return receipt
        except (control_client.ControlError, control_client.TransportError):
            pass
        await asyncio.sleep(1)


async def _run_monitor(record: dict, *, timeout_s: float) -> None:
    """Watch → format → deliver → verify. Never raises (logs instead);
    always leaves the record with a terminal state + retained result."""
    monitor_id = record["monitor_id"]
    until = record.get("until", "turn_end")
    # An empty baseline map means "level-triggered" for a turn_end watch,
    # but a final watch RE-ARMS into this dict as it skips interim turns —
    # pass the record's own dict (not a None) so that bookkeeping survives
    # the daemon-unreachable retry below instead of recounting from zero.
    baselines = record.get("baselines")
    if not baselines and until != "final":
        baselines = None
    # A negative budget is an adopted watch whose deadline already passed.
    budget = 0.0 if timeout_s < 0 else max(1.0, min(timeout_s, 86400.0))
    deadline = time.monotonic() + budget
    try:
        result = None
        launch = record.get("launch_receipt")
        if launch is not None:
            launch = await await_launch_confirmation(
                record["watching"][0], launch, socket_path=record.get("launch_socket_path"),
                timeout_s=min(360.0, max(0.0, deadline - time.monotonic())),
            )
            record["launch_receipt"] = launch
            if not launch["submitted"]:
                result = {"completed": [], "still_running": record["watching"],
                          "timed_out": False, "submitted": False,
                          "prompt_delivery": launch}
        receipt_id = record.get("input_delivery_id")
        if result is None and receipt_id:
            try:
                receipt = await asyncio.wait_for(
                    _watch_input_receipt(record["watching"][0], receipt_id),
                    timeout=max(0.0, deadline - time.monotonic()),
                )
                if receipt.get("status") != "written":
                    result = {"completed": [], "still_running": record["watching"],
                              "timed_out": False, "input_delivery": receipt}
            except asyncio.TimeoutError:
                result = {"completed": [], "still_running": record["watching"], "timed_out": True}
        while result is None:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                result = {
                    "completed": [], "still_running": record["watching"],
                    "timed_out": True,
                }
                break
            try:
                result = await _monitor_sessions(
                    record["watching"],
                    mode=record["mode"],
                    until=until,
                    timeout_s=remaining,
                    baselines=baselines,
                    report_anchors=record.get("report_anchors"),
                )
                break
            except control_client.TransportError as e:
                # Daemon briefly unreachable (restart) — the sessions
                # survive it (daemon-side persistence); retry.
                _log(f"{monitor_id}: daemon unreachable ({e}); retrying")
                await asyncio.sleep(5.0)
        if launch is not None:
            result["prompt_delivery"] = launch
            result["submitted"] = launch["submitted"]
        record["result"] = result
        record["state"] = "fired"
        persist_state()
        message = _format_fire_message(record, result)
        delivered = await _deliver_to_caller(record, message)
        record["delivered"] = delivered
        record["state"] = "delivered" if delivered else "undelivered"
        persist_state()
        if not delivered:
            _log(
                f"{monitor_id}: could not verify delivery to "
                f"{record['caller']} — result retained, readable via "
                "list_monitors"
            )
    except asyncio.CancelledError:
        # Cancellation is terminal from ANY in-flight state — a monitor
        # cancelled mid-delivery ("fired") must not resurrect as
        # "undelivered" and keep sending. Only the auto-replace path's
        # "replaced" label survives.
        if record["state"] not in ("replaced", "cancelled"):
            # Event-loop/MCP shutdown is not an operator cancellation and
            # must not erase an undelivered completion from the durable view.
            record["state"] = "interrupted"
        _persist_best_effort()
        raise
    except Exception as e:  # noqa: BLE001 — background task, never raise
        record["state"] = "error"
        record["error"] = str(e)
        _persist_best_effort()
        _log(f"{monitor_id}: monitor loop crashed: {e!r}")


def _fmt_exit_ts(value) -> str | None:
    """Render a unix timestamp the way the daemon does
    (`YYYY-MM-DDTHH:MM:SSZ`), or None when there's nothing usable."""
    try:
        ts = float(value)
    except (TypeError, ValueError):
        return None
    if ts <= 0:
        return None
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(ts))


def _entry_lines(entry: dict) -> list[str]:
    """Render ONE completed session as fire-message lines.

    Two UX rules live here:

    3b — a KILLED session is announced as killed. Its transcript tail is
    whatever it happened to be saying when the SIGKILL landed, so it is
    printed on its own explicitly-labelled line, never in the
    `- <uid> (<status>): <content>` slot where a reader (or a parsing
    orchestrator) would take it for the worker's final report.

    3c — a fire is flagged when it is not a confirmed completion:
    transcript-derived idle (the PTY is still live, so background work
    may be running), and idle-but-alive sessions generally (an agent
    pausing between turns looks identical to one that finished).

    4a — a session that called `report_done` is announced as REPORTED,
    with its own reason, and the "this may be an interim turn" caveat is
    dropped: that caveat exists precisely because there was no done
    signal, and repeating it over an explicit one would teach readers to
    ignore it. An exited session that reported first is credited for it
    too — "it finished and stopped" is a different event from "it
    stopped".

    Everything is APPEND-ONLY relative to the historical
    `- <uid> (<status>): <content>` line — annotations are indented
    continuation lines — so existing consumers keep parsing.
    """
    uid = entry.get("session_uid", "?")
    if entry.get("kind") == "shell":
        status = entry.get("status", "quiet")
        return [f"- {uid} (shell {status}): PTY {status}; no assistant reply."]
    status = entry.get("status", "?")
    lm = entry.get("last_message") or {}
    content = (lm.get("content") or "").strip()
    if len(content) > _LAST_MESSAGE_CHARS:
        content = (
            content[:_LAST_MESSAGE_CHARS]
            + f"… [truncated — read_last_turn('{uid}') for the rest]"
        )

    lines: list[str] = []
    killed = bool(entry.get("killed"))
    if killed:
        killer = entry.get("killed_by")
        when = _fmt_exit_ts(entry.get("exited_at"))
        head = f"- {uid} (killed"
        if killer:
            head += f" by {killer}"
        if when:
            head += f" at {when}"
        lines.append(head + ")")
        if content:
            lines.append(
                f"  last transcript fragment before kill: {content}"
            )
    elif content:
        lines.append(f"- {uid} ({status}): {content}")
    else:
        lines.append(f"- {uid} ({status})")

    if entry.get("completion_kind") == "no_turn":
        lines.append("  no_turn: input was submitted, but no engine turn was observed; no new reply")
    reported = bool(entry.get("reported_done"))
    if reported:
        when = _fmt_exit_ts(entry.get("reported_done_at"))
        head = "  reported done"
        if entry.get("state") == "exited":
            head = "  reported done before exiting"
        if when:
            head += f" at {when}"
        why = (entry.get("report_reason") or "").strip()
        lines.append(f"{head}: {why}" if why else head)
    skipped = entry.get("interim_turn_ends") or 0
    if skipped:
        lines.append(
            f"  (final watch: {skipped} interim turn "
            f"end{'s' if skipped > 1 else ''} passed before this — the "
            "session paused and resumed rather than finishing)"
        )
    if entry.get("idle_source") == "transcript":
        lines.append(
            "  turn ended per transcript; PTY still active — background "
            "work may still be running"
        )
    agent = engine_state(entry)
    if agent is not None:
        if agent.get("state") == "working-background":
            lines.append("  foreground turn ended; background work is still running")
        elif agent.get("state") == "waiting-on-human":
            lines.append("  human input or permission needed; this is not a done report")
        elif agent.get("state") == "errored":
            lines.append("  the engine reported an error; inspect it before continuing")
    if not killed and not reported and entry.get("state") != "exited":
        lines.append(
            "  (no explicit done-report — this may be an interim turn, "
            "not completion)"
        )
    return lines


def _format_fire_message(record: dict, result: dict) -> str:
    """The text injected into the caller's session. Starts with the
    marker (also used for delivery verification)."""
    lines: list[str] = []
    head = f"[cm-monitor {record['monitor_id']} fired]"
    if result.get("input_delivery"):
        receipt = result["input_delivery"]
        return (f"{head} Input delivery {receipt.get('id')} to {receipt.get('session_uid')} is uncertain. "
                "It may have been partially or fully submitted. Inspect the composer and transcript before any retry; no replay was attempted.")
    if result.get("error"):
        return f"{head} Watch refused: {result.get('message', result['error'])}"
    if result.get("submitted") is False and result.get("prompt_delivery"):
        receipt = result["prompt_delivery"]
        uncertainty = (
            " The daemon lost the confirmation receipt after a restart or session change; "
            "delivery is unknown, not failed."
            if receipt.get("reason") in ("confirmation_lost_or_session_replaced", "input_uncertain", "pty_write_not_engine_confirmed") else ""
        )
        return (f"{head} Initial prompt submission unconfirmed for "
                f"{', '.join(record['watching'])}: {receipt.get('reason')}. "
                f"{uncertainty} submitted=false means no confirmation, not proof of no delivery. "
                "Inspect its state/transcript before "
                "re-sending to avoid a duplicate prompt. No completion is claimed.")
    if record["note"]:
        head += f" {record['note']}"
    lines.append(head)
    if result.get("timed_out"):
        if record.get("until") == "final":
            lines.append(
                "The watch TIMED OUT: the session(s) below never exited and "
                "never called report_done. They may still be working — check "
                "with list_sessions / read_last_turn before assuming failure."
            )
        else:
            lines.append(
                "The watch TIMED OUT before every watched session finished."
            )
    for entry in result.get("completed", []):
        lines.extend(_entry_lines(entry))
    still = result.get("still_running") or []
    if still:
        lines.append(f"Still running: {', '.join(still)}")
    # Only claim the workers are at their prompt when at least one
    # actually is: a batch of exited/killed sessions has nothing to send
    # a follow-up to, and saying otherwise sends the orchestrator
    # prompting a corpse. `still_running` is part of that judgement — a
    # mode="any" fire whose first completer exited must NOT tell the
    # orchestrator that the live siblings listed one line above are gone.
    done = result.get("completed") or []
    all_exited = bool(done) and all(e.get("state") == "exited" for e in done)
    if not done:
        # NOBODY finished — a pure timeout. The trailer chain below is
        # written about completers, so without this arm the generic
        # "the completed worker(s) are now awaiting input" fired over an
        # empty list, announcing the readiness of zero workers. Observed
        # live (mon-7a1643): timed_out, completed [], one still_running.
        if still:
            lines.append(
                "(Async monitor notification. NOTHING finished inside the "
                "watch budget. The session(s) above are still LIVE but NO "
                "LONGER WATCHED — re-arm with monitor_sessions to be woken "
                "when they finish, or re-arm with until=\"final\" and a "
                "larger timeout_s to be woken once, when they report done. "
                "Check on them with list_sessions / read_last_turn before "
                "assuming failure.)"
            )
        else:
            lines.append(
                "(Async monitor notification. NOTHING finished inside the "
                "watch budget and no session is still being watched — every "
                "target was already gone or unresolvable. Check with "
                "list_sessions(include_exited=true).)"
            )
    elif all_exited and still:
        lines.append(
            "(Async monitor notification. The completed session(s) above "
            "EXITED — there is no prompt left to send them follow-ups; "
            "read what they left with read_last_turn. The still-running "
            "session(s) are live but NO LONGER WATCHED — re-arm with "
            "monitor_sessions to be woken when they finish.)"
        )
    elif all_exited:
        lines.append(
            "(Async monitor notification. The watched session(s) have "
            "EXITED — there is no prompt left to send follow-ups to. Read "
            "what they left with read_last_turn, or start a fresh session.)"
        )
    elif any(e.get("status") in ("needs_human", "errored") for e in done):
        lines.append(
            "(Async monitor notification. A watched session needs attention. "
            "Inspect its agent_state and read_last_turn; a human wait or error "
            "does not mean the work is finished.)"
        )
    else:
        lines.append(
            "(Async monitor notification. The completed worker(s) are now "
            "awaiting input — continue orchestrating: read full output with "
            "read_last_turn, send follow-ups with send_input, or finish up. "
            "Prompting a worker again auto-registers a fresh monitor.)"
        )
    lines.append(
        "Before responding, inspect pending results and continue the existing task. "
        "Do not repeat a completed answer or summary; report only meaningful "
        "changes, blockers, or decisions needing Owner. If nothing needs attention, "
        "no user-facing update is needed."
    )
    return "\n".join(lines)


async def _deliver_to_caller(record: dict, message: str) -> bool:
    """Publish once to the shared native queue; no terminal or Stop-hook fallback.

    True requires an observed inbound marker. Pending/submitted/uncertain work
    stays durable after this bounded receipt wait, including MCP disconnects.
    """
    from mcp_server.notifications import Queue
    queue = Queue(record["caller"])
    event_id = f"monitor:{record['monitor_id']}"
    record["notification_id"] = event_id
    # Preserve the drain obligation before publication, including a process
    # shutdown or cancellation racing the native consumer's claim.
    record["delivery_uncertain"] = True
    persist_state()
    try:
        queue.publish(event_id, "session_monitor", message,
                      f"[cm-monitor {record['monitor_id']}")
    except ValueError:
        # The ID is already taken: a predecessor MCP process published this
        # monitor's notice before handing the watch over. One monitor is one
        # wake, so verify that notice instead of sending a second one.
        if queue.get(event_id) is None:
            raise
    deadline = time.monotonic() + VERIFY_WINDOW_S
    while time.monotonic() < deadline:
        event = queue.get(event_id)
        record["delivery_status"] = event["status"]
        record["delivery_uncertain"] = event["status"] not in {"observed", "cancelled"}
        if event["status"] == "observed":
            return True
        if event["status"] in {"uncertain", "cancelled"}:
            return False
        await asyncio.sleep(.25)
    return False


def _purge_inbox(caller: str, monitor_id: str) -> None:
    """Remove any not-yet-consumed inbox files this monitor wrote, so a
    cancelled monitor can't ghost-deliver at the caller's next turn
    boundary."""
    inbox = os.path.join(INBOX_ROOT, caller)
    try:
        names = os.listdir(inbox)
    except OSError:
        return
    for name in names:
        if name.endswith(f"-{monitor_id}.json"):
            try:
                os.remove(os.path.join(inbox, name))
            except OSError:
                pass


# An unverified delivery can still have durable pending work after the bounded
# receipt wait finished. Cancellation must cover that work too.
_LIVE_STATES = ("watching", "fired", "undelivered")


def _cancel_record(m: dict) -> None:
    """Terminal cancel from ANY state: stop the watch task (also aborts
    an in-flight receipt wait) and retract pending native messages.
    Legacy inbox files are purged for rolling-upgrade compatibility.
    Retained results stay readable via list_monitors."""
    task = m.get("task")
    if task is not None and not task.done():
        task.cancel()
    if m["state"] in _LIVE_STATES:
        m["state"] = "cancelled"
    _purge_inbox(m["caller"], m["monitor_id"])
    from mcp_server.notifications import Queue
    event = Queue(m["caller"]).cancel(f"monitor:{m['monitor_id']}")
    if event:
        m["delivery_status"] = event["status"]
        m["cancellation_retracted"] = event["status"] == "cancelled"
        m["delivery_uncertain"] = event["status"] not in {"observed", "cancelled"}
    _persist_best_effort()


def cancel_monitor(monitor_id: str) -> dict:
    from mcp_server.notifications import Queue
    for record in _MONITORS.values():
        _refresh_delivery(record)
    if monitor_id in ("all", "*"):
        live = [m for m in _MONITORS.values() if m["state"] in _LIVE_STATES]
        for m in live:
            _cancel_record(m)
        cancelled = [m["monitor_id"] for m in live]
        # Pending fire messages outlive MCP reconnections/registry pruning.
        if _self_uid():
            queue = Queue.own()
            for event in queue.snapshot()["notifications"]:
                if event["source"] == "session_monitor" and event["status"] == "pending":
                    event = queue.cancel(event["id"])
                    if event["status"] == "cancelled":
                        mid = event["id"].removeprefix("monitor:")
                        if mid not in cancelled:
                            cancelled.append(mid)
        return {
            "cancelled": cancelled,
            "count": len(cancelled),
        }
    m = _MONITORS.get(monitor_id)
    if m is None:
        if _self_uid():
            event = Queue.own().cancel(f"monitor:{monitor_id}")
            if event:
                return {"monitor_id": monitor_id, "delivery_status": event["status"],
                        "cancellation_retracted": event["status"] == "cancelled"}
        return {"error": "not_found", "monitor_id": monitor_id}
    _cancel_record(m)
    return {"monitor_id": monitor_id, "state": m["state"]}


def _refresh_delivery(m: dict) -> None:
    if m.get("notification_id"):
        from mcp_server.notifications import Queue
        try:
            event = Queue(m["caller"]).get(m["notification_id"])
            if event:
                m["delivery_status"] = event["status"]
                m["delivered"] = event["status"] == "observed"
                m["delivery_uncertain"] = event["status"] not in {"observed", "cancelled"}
                if m["delivered"] and m["state"] in {"undelivered", "interrupted", "error"}:
                    m["state"] = "delivered"
        except (OSError, ValueError):
            m["delivery_status"] = "state_unavailable"
            m["delivery_uncertain"] = True


def list_monitors() -> dict:
    """Snapshot for the read-only tool. Strips the asyncio task."""
    out = []
    for m in _MONITORS.values():
        _refresh_delivery(m)
        out.append({k: v for k, v in m.items() if k not in {"task", "launch_socket_path"}})
    try:
        persist_state()
        durable = monitor_state.read()
    except (OSError, ValueError):
        durable = {"available": False, "error": "Durable monitor journal is unreadable."}
    return {"monitors": out, "durable": durable}


# ── Adoption across an MCP activation (doc/mcp-managed-activation.md §5) ──

PREDECESSOR_EXIT_WAIT_S = 120.0
ADOPT_ATTEMPTS = 5
ADOPT_RETRY_S = 2.0


async def adopt_predecessor(identity: tuple[int, str] | None = None) -> list[str]:
    """Resume the watches of the MCP process this one replaced.

    `identity` is the predecessor's (pid, start time), from the proxy's
    CM_MCP_PREDECESSOR_PID/START by default; pid alone could name a reused
    process. Waits for that process to exit first (its shutdown writes its
    last journal state), then moves its unfinished records here in one
    atomic journal write and restarts each watch from its ORIGINAL baseline
    and deadline. A turn that ended during the swap is still a new edge
    against that baseline, so it fires exactly once: the notice ID is the
    monitor ID, and a predecessor's already-published notice is verified,
    never duplicated (_deliver_to_caller)."""
    from mcp_server import activation
    identity = identity or activation.predecessor()
    if not identity or not identity[1]:
        return []
    pid, start = identity
    deadline = time.monotonic() + PREDECESSOR_EXIT_WAIT_S
    while activation.process_alive(pid, start):
        if time.monotonic() > deadline:
            _log(f"predecessor {pid} still alive; not adopting its monitors")
            return []
        await asyncio.sleep(0.2)
    taken = None
    for attempt in range(ADOPT_ATTEMPTS):
        try:
            taken = await asyncio.to_thread(monitor_state.adopt, pid, start)
            break
        except (OSError, ValueError) as exc:
            # A failed write changed nothing: the predecessor still owns its
            # records, so retrying cannot duplicate them.
            _log(f"could not adopt monitors from {pid} ({type(exc).__name__}); "
                 f"attempt {attempt + 1}/{ADOPT_ATTEMPTS}")
            await asyncio.sleep(ADOPT_RETRY_S)
    if taken is None:
        return []
    loop = asyncio.get_running_loop()
    for mid, saved in taken.items():
        if mid in _MONITORS:
            continue
        record = {
            "note": "", "source": "explicit", "result": None, "delivered": None,
            "report_anchors": {}, "launch_receipt": None, "launch_socket_path": None,
            **saved,
            "caller": saved.get("caller") or _self_uid(),
            "state": "watching",
            "task": None,
        }
        record["baselines"] = record.get("baselines") or {}
        remaining = float(record.get("deadline_at") or 0) - time.time()
        _MONITORS[mid] = record
        record["task"] = loop.create_task(
            _run_monitor(record, timeout_s=remaining if remaining > 0 else -1.0),
            name=f"cm-monitor-{mid}")
    if taken:
        _persist_best_effort()
        _log(f"adopted {len(taken)} monitor(s) from predecessor {pid}")
    return list(taken)
