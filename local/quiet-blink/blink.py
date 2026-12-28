#!/usr/bin/env python3
"""Draw the state circle of every Claude pane and every space in herdr's sidebar (token $dot,
in place of state_icon; see ~/.config/herdr/config.toml), and put every agent in a sidebar section
(token section, shown by our herdr build's [ui.sidebar.agents] sections): idle, active, or
snoozed, which an idle agent dragged onto Snoozed stays in until it does something.

Quiet is herdr saying idle or done and Claude's own session file saying "idle": a solid blue
circle. A background shell that serves a TCP port (a dev server) does not count. Anything
else is active and blinks: pink while working or with background shells
still running ("shell"), red when blocked. A space blinks while any of its agents is active.
The value carries the color as trailing zero-width spaces, which the config's rules tell
apart. Each Claude pane also carries its tab's color as tab_bg, which our herdr build
(rdelpret/herdr, branch tab-colors) paints the tab with. A short TTL clears every circle if
this loop dies."""
import glob, json, os, socket, subprocess, sys, time

SOCK = os.environ.get("HERDR_SOCKET_PATH") or os.path.expanduser("~/.config/herdr/herdr.sock")
SOURCE = "custom:quiet-blink"         # $dot, which blinks
GROUP_SOURCE = "custom:quiet-blink-group"  # $group and section, which change rarely
DROP_SOURCE = "custom:sidebar-drop"        # section_drop, set by dragging a row in our herdr build
# Snoozed agents by session id (a Claude or OpenCode session keeps its id across herdr
# restarts, a pane does not), kept here so a snooze outlives the server.
SNOOZED = os.path.join(os.path.dirname(os.path.abspath(__file__)), "snoozed.json")


def load_snoozed():
    try:
        with open(SNOOZED) as f:
            return set(json.load(f))
    except (OSError, ValueError):
        return set()


def save_snoozed(keys):
    tmp = SNOOZED + ".tmp"
    with open(tmp, "w") as f:
        json.dump(sorted(keys), f)
    os.replace(tmp, SNOOZED)


def snooze_key(agent):
    """What a snooze is kept under: the agent's session id, else its pane."""
    return (agent.get("agent_session") or {}).get("value") or "pane:" + agent["pane_id"]
TAB_SOURCE = "custom:quiet-blink-tab"      # tab_bg, which our herdr build colors tabs with
# Tab styles by state, as (background, text, mark color): a dark tint of the state's color
# with a mark before the name (the mark itself comes per tick).
TAB_STYLE = {
    "idle": ("#22324a", "#9cc4ef", "#61afef"),
    "active": ("#3f2734", "#f2c4d6", "#e8a0bf"),
    "blocked": ("#422428", "#f0a6ab", "#e06c75"),
    "snoozed": ("#23262d", "#5c6370", "#5c6370"),
}
# The tab you are on keeps its state's color, lifted, with bright bold text.
TAB_FOCUS = {
    "idle": ("#34557f", "#ffffff"),
    "active": ("#6a3d55", "#ffffff"),
    "blocked": ("#6e3339", "#ffffff"),
    "snoozed": ("#3a3f4b", "#d7dae0"),
}
VIEW_SOURCE = "plugin:local.quiet-blink"
TICK = 1 / 8  # the spinner's frame time: 8 frames a second, two turns
TAB_PULSE_TICKS = 5  # ticks per half of a tab's pulse
REFRESH = 20  # seconds between re-reports of a value that has not changed
TTL = 60000   # a steady value outlives its refresh; a blinking one is re-sent every tick
BLINK_TTL = 3000
SESSIONS = os.path.expanduser("~/.claude/sessions/*.json")

Z = "\u200b"
GREEN, GRAY = "●", "●" + Z * 3
# An active agent's circle is a spinner whose frames alternate two pinks.
# A head and two trailing dots circling clockwise. The sidebar's ring is vertical, two dots
# wide and three tall in one braille cell (its lower three rows, so it does not sit against
# the top); the tabs' is horizontal, three wide and two tall across two cells.
FRAMES = ("⡆", "⠖", "⠲", "⢰", "⣠", "⣄")
TAB_FRAMES = ("⠦⠀", "⠖⠀", "⠒⠂", "⠐⠆", "⠠⠆", "⠤⠄")
BLANK = "⠀"  # pads a tab's one-cell mark to the tab spinner's two cells
ZWNJ = "\u200c"  # marks a blocked spinner's dim half


WJ = "\u2060"  # word joiner: marks the spinner's lighter frames


def spinner(tick, blocked, on):
    """An active agent's circle: a frame of the spinner, which the config colors pink, every
    other one marked (leading word joiner) for the lighter pink. A blocked agent's spinner
    turns red and blinks with the pulse `on`: a leading zero-width space for red, a zero-width
    non-joiner for its dim half."""
    frame = FRAMES[tick % len(FRAMES)]
    if blocked:
        return (Z if on else ZWNJ) + frame
    return (WJ if tick % 2 else "") + frame

def call(method, params):
    """One request on herdr's socket, which takes one per connection."""
    s = socket.socket(socket.AF_UNIX)
    s.settimeout(5)
    try:
        s.connect(SOCK)
        s.sendall((json.dumps({"id": "quiet-blink", "method": method, "params": params}) + "\n").encode())
        buf = b""
        while not buf.endswith(b"\n"):
            c = s.recv(1 << 16)
            if not c:
                break
            buf += c
        return json.loads(buf)
    finally:
        s.close()

def call_all(reqs):
    """Send this tick's reports back to back: each takes well under a millisecond, while a
    thread pool cost ~100ms a tick."""
    for r in reqs:
        call(*r)

def set_view():
    call("agent.view.set", {"source": VIEW_SOURCE, "label": "idle / active / snoozed", "sort": [
        {"field": {"token": "group"}}, {"field": "workspace_order"}, {"field": "tab_order"}, {"field": "pane_order"}]})

def claude_status():
    out, ps = {}, None
    for f in glob.glob(SESSIONS):
        try:
            d = json.load(open(f))
            os.kill(d["pid"], 0)
            st = d.get("status")
            if st == "shell":
                ps = ps if ps is not None else process_table()
                st = "idle" if only_servers(d["pid"], ps) else st
            out[d["sessionId"]] = st
        except (OSError, ValueError, KeyError):
            pass
    return out

SNAPSHOT = "/.claude/shell-snapshots/"
_serving = {}  # shell pid -> (checked at, serves a port)

def descendants(pid, kids):
    out, todo = [], [pid]
    while todo:
        p = todo.pop()
        out.append(p)
        todo.extend(kids.get(p, ()))
    return out

def only_servers(claude_pid, ps):
    """Whether every background shell of claude_pid serves a TCP port (a dev server, which never
    finishes, so it does not keep the agent active). ps is this tick's process table."""
    kids, shells = {}, []
    for pid, ppid, cmd in ps:
        kids.setdefault(ppid, []).append(pid)
        if ppid == claude_pid and SNAPSHOT in cmd:
            shells.append(pid)
    if not shells:
        return False
    now = time.monotonic()
    for sh in shells:
        at, serves = _serving.get(sh, (None, False))
        if not serves and (at is None or now - at > 10):
            pids = ",".join(map(str, descendants(sh, kids)))
            lsof = subprocess.run(["lsof", "-nP", "-a", "-p", pids, "-iTCP", "-sTCP:LISTEN"], capture_output=True, text=True)
            serves = bool(lsof.stdout.strip())
            _serving[sh] = (now, serves)
        if not _serving[sh][1]:
            return False
    return True

def process_table():
    out = []
    for line in subprocess.run(["ps", "-axo", "pid=,ppid=,command="], capture_output=True, text=True).stdout.splitlines():
        parts = line.split(None, 2)
        if len(parts) == 3 and parts[0].isdigit() and parts[1].isdigit():
            out.append((int(parts[0]), int(parts[1]), parts[2]))
    return out

_status = {}

def watch_status():
    """Keep _status current off the blink loop: reading the process table takes ~100ms."""
    global _status
    while True:
        try:
            _status = claude_status()
        except Exception as e:  # never let the watcher die; the loop keeps the last reading
            print("status:", e, file=sys.stderr, flush=True)
        time.sleep(2)

def main():
    import threading
    threading.Thread(target=watch_status, daemon=True).start()
    last, sent_at, misses, on, viewed, tick = {}, {}, 0, True, 0.0, 0
    next_at = time.monotonic()
    snoozed = load_snoozed()

    def due(key, value, blinking):
        """Whether key's value needs sending now: a blink every tick, a steady value on change
        or at its refresh."""
        now = time.monotonic()
        if blinking or value != last.get(key) or now - sent_at.get(key, 0) > REFRESH:
            last[key], sent_at[key] = value, now
            return True
        return False

    while True:
        try:
            agents = call("agent.list", {})["result"]["agents"]
            spaces = call("workspace.list", {})["result"]["workspaces"]
            misses = 0
        except (OSError, ValueError, KeyError):
            misses += 1
            if misses > 50:  # herdr's server is gone
                sys.exit(0)
            time.sleep(TICK * 5)
            continue
        now = time.monotonic()
        if now - viewed > 30:  # again now and then, in case herdr restarted under us
            try:
                set_view()
                viewed = now
            except (OSError, ValueError):
                pass
        status = _status
        reqs, active_ws, tab_rank, tab_snoozed = [], set(), {}, set()
        ws_agents, ws_snoozed = {}, {}  # agents, and snoozed agents, per space
        snoozed_before = set(snoozed)
        for a in agents:
            pane, hs = a["pane_id"], a.get("agent_status")
            claude = a.get("agent") == "claude"
            if claude:
                quiet = hs in ("idle", "done") and status.get((a.get("agent_session") or {}).get("value")) == "idle"
            else:  # other agents (OpenCode) have no session file: herdr's status alone
                quiet = hs in ("idle", "done")
            # Dragging a row onto a section leaves section_drop on it, which is read here and
            # cleared: the snooze itself lives in snoozed.json. It holds while the agent stays
            # quiet; any activity, or a drop on another section, ends it.
            key = snooze_key(a)
            drop = (a.get("tokens") or {}).get("section_drop")
            if drop:
                reqs.append(("pane.report_metadata", {"pane_id": pane, "source": DROP_SOURCE,
                             "tokens": {"section_drop": None}}))
                if drop == "snoozed" and not (hs in ("working", "blocked")):
                    snoozed.add(key)
                else:
                    snoozed.discard(key)
            # Only real work ends a snooze: right after a restart an agent's state is briefly
            # unknown, which is not activity.
            sid = (a.get("agent_session") or {}).get("value")
            working = hs in ("working", "blocked") or (claude and status.get(sid) in ("busy", "shell"))
            if key in snoozed and working:
                snoozed.discard(key)
            section = "snoozed" if key in snoozed else ("idle" if quiet else "active")
            ws = a.get("workspace_id")
            ws_agents[ws] = ws_agents.get(ws, 0) + 1
            if section == "snoozed":
                tab_snoozed.add(a.get("tab_id"))
                ws_snoozed[ws] = ws_snoozed.get(ws, 0) + 1
            group = {"idle": "1-idle", "active": "2-active", "snoozed": "3-snoozed"}[section]
            if due("group:" + pane, group, False):
                reqs.append(("pane.report_metadata", {"pane_id": pane, "source": GROUP_SOURCE,
                             "tokens": {"group": group, "section": section}, "ttl_ms": TTL}))
            if not quiet:
                active_ws.add(a.get("workspace_id"))
            rank = 2 if hs == "blocked" else (0 if quiet else 1)
            tab_rank[a.get("tab_id")] = max(rank, tab_rank.get(a.get("tab_id"), 0))
            value = GREEN if quiet else spinner(tick, hs == "blocked", on)
            if due(pane, value, not quiet):
                reqs.append(("pane.report_metadata", {"pane_id": pane, "source": SOURCE,
                             "tokens": {"dot": value}, "ttl_ms": TTL if quiet else BLINK_TTL}))
        # The tab bar reads a tab's color off the first agent pane it finds in the tab, so only
        # that pane carries it (the worst of the tab's agents).
        first_in_tab = {}
        for a in agents:
            if a.get("agent") in ("claude", "opencode"):
                first_in_tab.setdefault(a.get("tab_id"), a)
        for a in first_in_tab.values():
            rank = tab_rank.get(a.get("tab_id"), 0)
            busy = rank > 0  # an active or blocked tab's mark spins
            if busy:
                frame = TAB_FRAMES[tick % len(TAB_FRAMES)]
                state, mark = ("blocked" if rank == 2 else "active"), frame
            elif a.get("tab_id") in tab_snoozed:
                state, mark = "snoozed", "◌" + BLANK
            else:
                state, mark = "idle", "●" + BLANK
            bg, fg, mark_fg = TAB_STYLE[state]
            focus_bg, focus_fg = TAB_FOCUS[state]
            if due("tab:" + a["pane_id"], (state, mark), busy):
                reqs.append(("pane.report_metadata", {"pane_id": a["pane_id"], "source": TAB_SOURCE,
                             "tokens": {"tab_bg": bg, "tab_fg": fg, "tab_focus_bg": focus_bg,
                                        "tab_focus_fg": focus_fg, "tab_prefix": mark,
                                        "tab_prefix_fg": mark_fg},
                             "ttl_ms": BLINK_TTL if busy else TTL}))
        for sp in spaces:
            ws, hs = sp["workspace_id"], sp.get("agent_status")
            # A space whose every pane is an agent, all snoozed, leaves the sidebar's list (our
            # herdr build hides it); a plain terminal in it keeps it there.
            agents_here = ws_agents.get(ws, 0)
            hidden = (agents_here > 0 and sp.get("pane_count") == agents_here
                      and ws_snoozed.get(ws, 0) == agents_here)
            if due("wshide:" + ws, hidden, False):
                reqs.append(("workspace.report_metadata", {"workspace_id": ws, "source": GROUP_SOURCE,
                             "tokens": {"hidden": "1" if hidden else None}, "ttl_ms": TTL}))
            blinking = hs in ("blocked", "working") or ws in active_ws
            if blinking:
                value = spinner(tick, hs == "blocked", on)
            else:
                value = GREEN if hs in ("idle", "done") else GRAY
            if due("ws:" + ws, value, blinking):
                reqs.append(("workspace.report_metadata", {"workspace_id": ws, "source": SOURCE,
                             "tokens": {"dot": value}, "ttl_ms": BLINK_TTL if blinking else TTL}))
        if snoozed != snoozed_before:
            save_snoozed(snoozed)
        try:
            call_all(reqs)
        except (OSError, ValueError):
            pass
        tick += 1
        on = (tick // TAB_PULSE_TICKS) % 2 == 0
        # Frames keep time against a clock, so the work of a tick never stretches it.
        next_at = max(next_at + TICK, time.monotonic())
        time.sleep(max(0.0, next_at - time.monotonic()))

if __name__ == "__main__":
    main()
