#!/usr/bin/env bash
# ════════════════════════════════════════════════════════════════
#  supervisor.sh — launch the Tofu process-supervisor daemon
# ════════════════════════════════════════════════════════════════
#
#  The supervisor is the ALWAYS-ON root of the start/stop chain: it must
#  outlive any single Tofu server AND survive its own crashes. Two launch
#  methods, in order of preference:
#
#    1. systemd USER UNIT with Restart=always  → `./supervisor.sh install`
#    2. setsid session-leader + self-healing watchdog + PID file, for hosts
#       WITHOUT a systemd user session          → `./supervisor.sh daemon`
#
#  The `daemon` path is the durable fallback where `systemctl --user` is
#  unavailable (e.g. a cloud-IDE container with no user D-Bus). Unlike a bare
#  `nohup … &`, it (a) uses `setsid` so the watchdog becomes its OWN session
#  leader — fully detached from the launching terminal, so closing that
#  terminal (SIGHUP to the terminal's process group) can NOT reach it — and
#  (b) wraps tofu-manager in a restart loop so a crash self-heals, the one
#  capability plain nohup lacks. It records the watchdog PID in a PID file so
#  `status` / `stop` / `uninstall` can manage it deterministically.
#
#  Usage:
#    ./supervisor.sh install     # write + enable a systemd --user unit (preferred)
#    ./supervisor.sh daemon      # setsid + watchdog + PID file (no-systemd fallback)
#    ./supervisor.sh run         # run in the foreground (dev / debugging)
#    ./supervisor.sh status      # report both launch paths
#    ./supervisor.sh stop        # stop whichever path is active
#    ./supervisor.sh uninstall   # stop daemon + disable/remove the systemd unit
#    ./supervisor.sh nohup       # DEPRECATED alias → daemon (kept for muscle memory)
#
#  Configuration (env — set these before `install`/`daemon`, they are baked
#  into the systemd unit's Environment= lines). No auth token: Tofu is a
#  personal app and the code-server password already gates the proxy.
#    TOFU_SUPERVISOR_PROJECTS  ':'-separated ABSOLUTE project paths to allow.
#    TOFU_SUPERVISOR_PORT      default 15001
#    TOFU_SUPERVISOR_HOST      default 127.0.0.1
#    TOFU_SUPERVISOR_OWNER_PID optional ephemeral owner; unset for durable use
#    TOFU_MANAGER_BINARY       Optional explicit path to a compiled Rust
#                              tofu-manager binary. Unset auto-discovers the
#                              published data/releases/manager-current,
#                              target/release/tofu-manager, crate-local
#                              release output, or PATH and fails closed when
#                              absent.
#    TOFU_SERVER_BINARY        Optional serving binary pin. Unset defaults to
#                              data/releases/current/tofu-server when a release
#                              is published, then manager discovery.

set -euo pipefail
umask 077  # manager/worker logs are owner-only by logging contract

# One checkout has one lifecycle owner, even when a terminal's logical PWD
# uses a symlink alias. Launch argv, PID-file checks and control commands must
# all use the same physical path.
BASE_DIR="$(cd "$(dirname "$0")" && pwd -P)"

# A published release is the serving authority. Pin it for every manager child
# so a supervisor restart cannot fall back to a mutable checkout build output.
if [[ -z "${TOFU_SERVER_BINARY:-}" && -x "$BASE_DIR/data/releases/current/tofu-server" ]]; then
    export TOFU_SERVER_BINARY="$BASE_DIR/data/releases/current/tofu-server"
fi

# Publishing and verification are two steps, and this bounce is what made a
# killed deploy's release live on 2026-12-12. Read the release receipt
# (scripts/deploy_receipt.sh, schema tofu.deploy-receipt/v2; a v1 receipt that
# published a manager cannot be verified) and say out loud when the slot
# `current` names never finished verifying.
if [[ -e "$BASE_DIR/data/releases/current" ]] && [[ -x "$BASE_DIR/scripts/deploy_receipt.sh" ]] && command -v node >/dev/null 2>&1; then
    if ! _release_trust="$(bash "$BASE_DIR/scripts/deploy_receipt.sh" show \
            --release-root "$BASE_DIR/data/releases" 2>/dev/null)"; then
        echo "supervisor: WARNING: ${_release_trust:-the current release has no completed deploy receipt}; the supervisor would serve an unverified release" >&2
    fi
    unset _release_trust
fi

# Resolve the sole Rust lifecycle manager binary, failing closed if absent.
# Called only by launch actions so status/stop/uninstall remain usable without
# a built binary on disk.
MANAGER_ARGV=()
MANAGER_LABEL="tofu-manager"
_resolve_manager() {
    local manager_bin=""
    if [[ -n "${TOFU_MANAGER_BINARY:-}" ]]; then
        if [[ ! -f "$TOFU_MANAGER_BINARY" || ! -x "$TOFU_MANAGER_BINARY" ]]; then
            echo "TOFU_MANAGER_BINARY='$TOFU_MANAGER_BINARY' is not an executable file. Build the Rust manager with: cargo build --release -p tofu-manager" >&2
            exit 1
        fi
        manager_bin="$TOFU_MANAGER_BINARY"
    elif [[ -f "$BASE_DIR/data/releases/manager-current/tofu-manager" && -x "$BASE_DIR/data/releases/manager-current/tofu-manager" ]]; then
        manager_bin="$BASE_DIR/data/releases/manager-current/tofu-manager"
    elif [[ -f "$BASE_DIR/target/release/tofu-manager" && -x "$BASE_DIR/target/release/tofu-manager" ]]; then
        manager_bin="$BASE_DIR/target/release/tofu-manager"
    elif _from_path="$(command -v tofu-manager 2>/dev/null)" && [[ -f "$_from_path" && -x "$_from_path" ]]; then
        manager_bin="$_from_path"
    else
        echo "Rust lifecycle manager binary 'tofu-manager' not found. Build it with: cargo build --release -p tofu-manager (or set TOFU_MANAGER_BINARY)." >&2
        exit 1
    fi
    MANAGER_ARGV=("$manager_bin" manager --source-root "$BASE_DIR")
    MANAGER_LABEL="$(basename "$manager_bin")"
}
UNIT_NAME="tofu-supervisor.service"
UNIT_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
UNIT_PATH="$UNIT_DIR/$UNIT_NAME"

# setsid/watchdog launch-path state, keyed per supervisor port: one checkout
# may host several supervisors (an isolated instance launched from the live
# checkout on another TOFU_SUPERVISOR_PORT), and each must own its own PID
# entry and launch lock, or status/stop/daemon address the wrong watchdog
# (incident 2026-11-17). The durable default port keeps the established
# names so a watchdog started before per-port entries stays addressable.
SUPERVISOR_DEFAULT_PORT=15001
SUPERVISOR_PORT="${TOFU_SUPERVISOR_PORT:-$SUPERVISOR_DEFAULT_PORT}"
if [[ ! "$SUPERVISOR_PORT" =~ ^[1-9][0-9]{0,4}$ ]] || (( SUPERVISOR_PORT > 65535 )); then
    echo "TOFU_SUPERVISOR_PORT must be a TCP port number, got: $SUPERVISOR_PORT" >&2
    exit 2
fi
# Bake the effective port into the supervisor's own environment. The manager
# forwards it to the managed worker so the browser restart/shutdown door can
# reach this exact loopback port (including the default 15001).
export TOFU_SUPERVISOR_PORT="$SUPERVISOR_PORT"
if [[ "$SUPERVISOR_PORT" == "$SUPERVISOR_DEFAULT_PORT" ]]; then
    PID_FILE="$BASE_DIR/data/supervisor.pid"
    LAUNCH_LOCK_FILE="$BASE_DIR/data/.supervisor-launch.lock"
else
    PID_FILE="$BASE_DIR/data/supervisor-$SUPERVISOR_PORT.pid"
    LAUNCH_LOCK_FILE="$BASE_DIR/data/.supervisor-launch-$SUPERVISOR_PORT.lock"
fi
LOG_FILE="$BASE_DIR/logs/server-manager.log"
WATCHDOG_RESTART_SECS=2          # base backoff after a healthy run dies
WATCHDOG_MAX_BACKOFF_SECS=60     # ceiling for the escalating backoff
WATCHDOG_HEALTHY_SECS=15         # a run lasting >= this is "healthy" → reset backoff

_check_projects() {
    if [[ -z "${TOFU_SUPERVISOR_PROJECTS:-}" ]]; then
        echo "TOFU_SUPERVISOR_PROJECTS is empty — managing this project only:" >&2
        echo "  $BASE_DIR" >&2
    fi
}

# ── setsid/watchdog helpers ─────────────────────────────────────

# True iff the given PID is still this checkout's live watchdog session leader.
_pid_is_watchdog() {
    local pid="$1"
    [[ "$pid" =~ ^[0-9]+$ ]] || return 1
    kill -0 "$pid" 2>/dev/null || return 1
    local cmdline
    # -ww: without it ps cuts args at an inherited $COLUMNS (readline-using
    # parents export COLUMNS=80). A long checkout path then hides the live
    # watchdog from status/stop, and daemon launches a second owner.
    cmdline="$(ps -ww -p "$pid" -o args= 2>/dev/null || true)"
    [[ "$cmdline" == *"$BASE_DIR/supervisor.sh __watchdog__"* ]]
}

# True iff the PID file names a live process (the watchdog session leader).
_daemon_alive() {
    [[ -f "$PID_FILE" ]] || return 1
    local pid
    pid="$(cat "$PID_FILE" 2>/dev/null || true)"
    _pid_is_watchdog "$pid"
}

# Durable daemons intentionally have no process owner. Ephemeral test/dev
# launchers may opt in so an interrupted caller cannot leave this self-healing
# watchdog resident under PID 1 forever.
_owner_alive() {
    local owner_pid="${TOFU_SUPERVISOR_OWNER_PID:-}"
    [[ -z "$owner_pid" ]] && return 0
    [[ "$owner_pid" =~ ^[1-9][0-9]*$ ]] || return 1
    kill -0 "$owner_pid" 2>/dev/null || return 1
    # Signal 0 still reaches an owner that exited but is not yet reaped; the
    # same rule as runtime_guards.pid_is_alive: a zombie whose last thread is
    # gone is dead. Without /proc the signal probe stands.
    local stat rest
    { read -r stat < "/proc/$owner_pid/stat"; } 2>/dev/null || return 0
    rest="${stat##*) }"
    local -a fields
    read -r -a fields <<< "$rest"
    [[ "${fields[0]:-}" != Z && "${fields[0]:-}" != X ]] && return 0
    [[ "${fields[17]:-}" =~ ^[0-9]+$ && "${fields[17]}" -gt 1 ]]
}

# The self-healing loop. Runs as the setsid session leader ($$ == session id
# == process-group id), so a group-directed signal reaches BOTH this loop and
# the current tofu-manager child. Restarts tofu-manager on crash; exits
# without restart when asked to stop.
cmd_watchdog() {
    _resolve_manager
    set +e   # the loop manages exit codes itself; do not let `wait` trip errexit
    # ``setsid`` detaches the session but does not close arbitrary inherited
    # descriptors. Test runners, IDEs, and calling terminals may have marked
    # control sockets inheritable; retaining them makes an otherwise-dead
    # caller and its deleted temporary tree look live forever. Keep only the
    # standard streams and Bash's script descriptor (255).
    if [[ -d "/proc/$$/fd" ]]; then
        local _fd_path _fd
        for _fd_path in /proc/$$/fd/*; do
            _fd="${_fd_path##*/}"
            [[ "$_fd" =~ ^[0-9]+$ ]] || continue
            [[ "$_fd" -le 2 || "$_fd" -eq 255 ]] && continue
            eval "exec ${_fd}>&-" 2>/dev/null || true
        done
    fi
    mkdir -p "$BASE_DIR/data" "$BASE_DIR/logs"
    echo "$$" > "$PID_FILE"

    local _stopping=0
    local _child=""
    _on_term() {
        _stopping=1
        [[ -n "$_child" ]] && kill -TERM "$_child" 2>/dev/null
    }
    trap _on_term TERM INT

    # Escalating backoff so a PERSISTENT fast failure — e.g. tofu-manager
    # exiting immediately because port 15001 is already bound (EADDRINUSE →
    # non-zero exit) — can NOT become a 2s CPU-pinning restart storm. A run
    # that dies quickly doubles the wait (capped); a run that stays up past
    # the healthy threshold resets it, so a genuine one-off crash still
    # recovers fast.
    local _backoff="$WATCHDOG_RESTART_SECS"
    echo "[watchdog] started (pid=$$) — supervising ${MANAGER_LABEL}, escalating backoff ${WATCHDOG_RESTART_SECS}..${WATCHDOG_MAX_BACKOFF_SECS}s"
    while [[ "$_stopping" -eq 0 ]]; do
        if ! _owner_alive; then
            echo "[watchdog] configured owner disappeared — retiring."
            break
        fi
        # The checkout path is this daemon's explicit ownership boundary. If
        # it is removed or moved away, tofu-manager's ownership check retires
        # it (watching the Rust manager manifest) and the watchdog must not
        # manufacture an immortal deleted-tree process by trying to restart
        # from a checkout that no longer exists.
        if [[ ! -f "$BASE_DIR/packages/tofu-manager/Cargo.toml" || ! -f "$BASE_DIR/supervisor.sh" ]]; then
            echo "[watchdog] source checkout disappeared — retiring."
            break
        fi
        local _t0
        _t0=$(date +%s)
        "${MANAGER_ARGV[@]}" &
        _child=$!
        wait "$_child"
        local code=$?
        if [[ "$_stopping" -ne 0 ]]; then
            break
        fi
        if ! _owner_alive; then
            echo "[watchdog] configured owner disappeared — retiring."
            break
        fi
        if [[ "$code" -eq 98 ]]; then
            # Port is already held (`EADDRINUSE`). If a live healthy supervisor
            # is already answering on this port, retire this duplicate watchdog
            # instead of emitting endless 60s retry spam.
            if command -v curl >/dev/null 2>&1 \
                && curl -fsS --max-time 2 "http://${SUPERVISOR_HOST:-127.0.0.1}:${SUPERVISOR_PORT:-15001}/health" >/dev/null 2>&1; then
                echo "[watchdog] live supervisor already healthy on ${SUPERVISOR_HOST:-127.0.0.1}:${SUPERVISOR_PORT:-15001} — retiring duplicate watchdog."
                break
            fi
        fi
        local _ran=$(( $(date +%s) - _t0 ))
        if [[ "$_ran" -ge "$WATCHDOG_HEALTHY_SECS" ]]; then
            # Healthy run → treat the death as a fresh incident, reset backoff.
            _backoff="$WATCHDOG_RESTART_SECS"
            echo "[watchdog] ${MANAGER_LABEL} exited (code=$code) after ${_ran}s — restarting in ${_backoff}s"
        else
            echo "[watchdog] ${MANAGER_LABEL} exited (code=$code) after only ${_ran}s (fast-fail, e.g. port in use) — backing off ${_backoff}s"
        fi
        sleep "$_backoff"
        # Escalate for the NEXT iteration if this one was a fast-fail.
        if [[ "$_ran" -lt "$WATCHDOG_HEALTHY_SECS" ]]; then
            _backoff=$(( _backoff * 2 ))
            [[ "$_backoff" -gt "$WATCHDOG_MAX_BACKOFF_SECS" ]] && _backoff="$WATCHDOG_MAX_BACKOFF_SECS"
        fi
    done
    rm -f "$PID_FILE"
    echo "[watchdog] stopped."
    exit 0
}

cmd_daemon() {
    _check_projects
    _resolve_manager
    mkdir -p "$BASE_DIR/data" "$BASE_DIR/logs"
    # Serialize concurrent terminal/cron/@reboot ensures. Close this fd in the
    # detached child so the launch mutex belongs only to this short command.
    exec 8>"$LAUNCH_LOCK_FILE"
    if command -v flock >/dev/null 2>&1; then
        flock -w 10 8 || { echo "Another manager launch is still in progress." >&2; exit 1; }
    fi
    if _daemon_alive; then
        echo "Supervisor watchdog already running (pid=$(cat "$PID_FILE"))."
        return 0
    fi
    # If a re-exec'd live tofu-manager is already healthy on SUPERVISOR_PORT
    # (even when supervisor.pid is missing/stale), do not spawn a duplicate
    # doomed watchdog beside it.
    if command -v curl >/dev/null 2>&1 \
        && curl -fsS --max-time 2 "http://${SUPERVISOR_HOST:-127.0.0.1}:${SUPERVISOR_PORT:-15001}/health" >/dev/null 2>&1; then
        echo "Supervisor already healthy on ${SUPERVISOR_HOST:-127.0.0.1}:${SUPERVISOR_PORT:-15001}."
        return 0
    fi
    # Stale PID file from an unclean exit — reclaim it.
    [[ -f "$PID_FILE" ]] && rm -f "$PID_FILE"

    if ! command -v setsid >/dev/null 2>&1; then
        echo "WARNING: 'setsid' not found (util-linux). Falling back to nohup — the" >&2
        echo "         watchdog still self-heals, but is NOT fully detached from this" >&2
        echo "         terminal's session. Prefer a host with setsid or systemd." >&2
        nohup bash "$BASE_DIR/supervisor.sh" __watchdog__ >>"$LOG_FILE" 2>&1 < /dev/null 8>&- &
    else
        # setsid makes the watchdog its own session leader → detached from the
        # launching terminal; a terminal-close SIGHUP can't reach it.
        setsid bash "$BASE_DIR/supervisor.sh" __watchdog__ >>"$LOG_FILE" 2>&1 < /dev/null 8>&- &
    fi

    # Wait up to 20s for the watchdog to write its PID file. Process creation
    # can be delayed for several seconds on a saturated CI/dev host; treating
    # that scheduler delay as a launch failure leaves a healthy detached
    # watchdog behind while reporting failure to the caller.
    local i
    for i in $(seq 1 100); do
        _daemon_alive && break
        sleep 0.2
    done
    if _daemon_alive; then
        echo "Supervisor watchdog started (pid=$(cat "$PID_FILE")), logging to $LOG_FILE"
        echo "  Stop with: ./supervisor.sh stop"
    else
        echo "Failed to start supervisor watchdog — see $LOG_FILE" >&2
        exit 1
    fi
}

# Stop the setsid/watchdog path by signalling the whole process group (the
# watchdog session leader PID doubles as the PGID), so both the watchdog and
# its current tofu-manager child go down together and no restart fires.
cmd_stop_daemon() {
    set +e
    if ! _daemon_alive; then
        [[ -f "$PID_FILE" ]] && rm -f "$PID_FILE"
        return 1
    fi
    local pid
    pid="$(cat "$PID_FILE")"
    # Negative PID → signal the process group. Fall back to the bare PID.
    kill -TERM "-$pid" 2>/dev/null || kill -TERM "$pid" 2>/dev/null || true
    local i
    for i in $(seq 1 75); do
        if ! _pid_is_watchdog "$pid"; then
            [[ -f "$PID_FILE" ]] && rm -f "$PID_FILE"
            echo "Supervisor watchdog stopped."
            return 0
        fi
        sleep 0.2
    done
    echo "Watchdog still alive after 15s — escalating to SIGKILL." >&2
    kill -KILL "-$pid" 2>/dev/null || kill -KILL "$pid" 2>/dev/null || true
    sleep 1
    [[ -f "$PID_FILE" ]] && rm -f "$PID_FILE"
    echo "Supervisor watchdog killed."
    return 0
}

# ── foreground / systemd paths ──────────────────────────────────

cmd_run() {
    _check_projects
    _resolve_manager
    exec "${MANAGER_ARGV[@]}"
}

cmd_install() {
    _check_projects
    _resolve_manager
    if ! command -v systemctl >/dev/null 2>&1; then
        echo "systemctl not found — this host has no systemd." >&2
        echo "Use './supervisor.sh daemon' instead (setsid + watchdog)." >&2
        exit 1
    fi
    mkdir -p "$UNIT_DIR"
    # Bake the current env into the unit so the daemon starts with the same
    # allow-list after a reboot. Only non-empty vars are emitted.
    {
        echo "[Unit]"
        echo "Description=Tofu process supervisor (remote start/stop)"
        echo "After=network.target"
        echo ""
        echo "[Service]"
        echo "Type=simple"
        echo "WorkingDirectory=$BASE_DIR"
        echo "ExecStart=${MANAGER_ARGV[*]}"
        echo "Restart=always"
        echo "RestartSec=2"
        [[ -n "${TOFU_SUPERVISOR_PROJECTS:-}" ]] && echo "Environment=TOFU_SUPERVISOR_PROJECTS=$TOFU_SUPERVISOR_PROJECTS"
        [[ -n "${TOFU_SUPERVISOR_PORT:-}" ]] && echo "Environment=TOFU_SUPERVISOR_PORT=$TOFU_SUPERVISOR_PORT"
        [[ -n "${TOFU_SUPERVISOR_HOST:-}" ]] && echo "Environment=TOFU_SUPERVISOR_HOST=$TOFU_SUPERVISOR_HOST"
        echo ""
        echo "[Install]"
        echo "WantedBy=default.target"
    } > "$UNIT_PATH"
    echo "Wrote $UNIT_PATH"
    systemctl --user daemon-reload
    systemctl --user enable --now "$UNIT_NAME"
    # Keep the unit running after logout (best-effort; needs admin on some hosts).
    loginctl enable-linger "$(whoami)" 2>/dev/null || \
        echo "NOTE: could not enable-linger; the unit stops at logout unless lingering is enabled by an admin."
    echo "Supervisor installed + started. Check: ./supervisor.sh status"
}

cmd_status() {
    if _daemon_alive; then
        echo "setsid watchdog: RUNNING (pid=$(cat "$PID_FILE"), pidfile=$PID_FILE)"
    else
        echo "setsid watchdog: not running (pidfile=$PID_FILE)"
    fi
    if command -v systemctl >/dev/null 2>&1; then
        echo "--- systemd --user unit ---"
        systemctl --user status "$UNIT_NAME" --no-pager 2>/dev/null || \
            echo "(no systemd user session / unit not installed)"
    fi
}

cmd_stop() {
    local acted=0
    if _daemon_alive; then
        cmd_stop_daemon || true
        acted=1
    fi
    if command -v systemctl >/dev/null 2>&1 && \
       systemctl --user is-active "$UNIT_NAME" >/dev/null 2>&1; then
        systemctl --user stop "$UNIT_NAME" && echo "systemd unit stopped." || true
        acted=1
    fi
    [[ "$acted" -eq 0 ]] && \
        echo "Supervisor not running (neither setsid watchdog nor systemd unit active)."
    return 0
}

cmd_uninstall() {
    # Tear down the setsid/watchdog path first (if any), then the systemd unit.
    if _daemon_alive; then
        cmd_stop_daemon || true
    fi
    systemctl --user disable --now "$UNIT_NAME" 2>/dev/null || true
    rm -f "$UNIT_PATH"
    systemctl --user daemon-reload 2>/dev/null || true
    echo "Removed $UNIT_PATH (and stopped any setsid watchdog)."
}

case "${1:-run}" in
    run)         cmd_run ;;
    daemon)      cmd_daemon ;;
    nohup)       echo "NOTE: 'nohup' is deprecated → running the setsid watchdog path." >&2
                 cmd_daemon ;;
    __watchdog__) cmd_watchdog ;;   # internal: the self-healing loop (do not call directly)
    install)     cmd_install ;;
    status)      cmd_status ;;
    stop)        cmd_stop ;;
    uninstall)   cmd_uninstall ;;
    *) echo "Usage: $0 {install|daemon|run|status|stop|uninstall}" >&2; exit 1 ;;
esac
