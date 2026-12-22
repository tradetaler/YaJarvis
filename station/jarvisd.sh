#!/bin/sh
# Джарвис на колонке: запуск, остановка, удаление. Всё лежит в /data/opt/jarvisd,
# системные файлы не меняются (профиль запуска Алисы подкладывается bind-mount'ом).
#   jarvisd.sh boot       — из /etc/init.d/S98jarvisd при загрузке (до старта Алисы)
#   jarvisd.sh start|stop — запустить/остановить сам jarvisd
#   jarvisd.sh status
#   jarvisd.sh uninstall  — убрать всё и перезагрузить колонку
D=/data/opt/jarvisd
RUN=/tmp/jarvisd
LAUNCH=/system/vendor/quasar/launch.json
NO_ALICE=$D/no-alice
PID=$RUN/jarvisd.pid
LOOP=$RUN/loop.pid
VQE_PID=$RUN/vqe.pid
RAW_SOCK=$RUN/raw_mic.sock
CTL_SOCK=$RUN/vqe.ctl
EMPTY_LAUNCH=$RUN/empty-launch.json
LOG=$RUN/jarvisd.log
INIT=/etc/init.d/S98jarvisd

mounted() { grep -q " $1 " /proc/mounts; }
running() { [ -f "$1" ] && kill -0 "$(cat "$1")" 2>/dev/null; }

no_alice_on() {
    echo 1 > /proc/sys/vm/overcommit_memory 2>/dev/null || true
    [ -x /system/vendor/quasar/activate_adb.sh ] && /system/vendor/quasar/activate_adb.sh check || true
    if [ -f "$LAUNCH" ] && ! mounted "$LAUNCH"; then
        printf '{}\n' > "$EMPTY_LAUNCH"
        mount --bind "$EMPTY_LAUNCH" "$LAUNCH"
    fi
    if ! running "$VQE_PID" && [ -x "$D/jarvis-vqe" ]; then
        start-stop-daemon -S -b -m -p "$VQE_PID" -x "$D/jarvis-vqe" -- \
            --mic-sock "$RUN/mic.sock" --raw-sock "$RAW_SOCK" --ctl-sock "$CTL_SOCK" \
            >>"$LOG" 2>&1
    fi
}

mic_on() {
    # В автономном режиме (no-alice) микрофон ведёт jarvis-vqe без Алисы.
    # Без jarvis-vqe Алису не выключаем: иначе колонка остаётся совсем без микрофона.
    if [ -f "$NO_ALICE" ]; then
        if [ -x "$D/jarvis-vqe" ]; then
            no_alice_on
            return 0
        fi
        echo "no-alice: нет jarvis-vqe, оставляю микрофон через Алису" >>"$LOG"
    fi
    # профиль запуска Алисы с нашим vqe_tap.so; если не получилось — Джарвис работает без микрофона
    [ -f "$D/no-mic" ] && return 0
    mounted "$LAUNCH" && return 0
    core="$D/jarvisd"
    [ -x "$core" ] || core="$D/jarvisd.next-rust"
    if "$core" patch-launch "$LAUNCH" "$RUN/launch.json" "$D/vqe_tap.so" "$RUN/mic.sock" 2>>"$LOG"; then
        mount --bind "$RUN/launch.json" "$LAUNCH"
    fi
}

loop() {
    exec "$D/jarvis-supervisor" "$D" "$RUN" >>"$RUN/supervisor.log" 2>&1
}

start() {
    mkdir -p "$RUN"
    [ -f "$NO_ALICE" ] && [ -x "$D/jarvis-vqe" ] && no_alice_on
    running "$LOOP" && return 0
    [ -x "$D/jarvis-supervisor" ] || return 1
    # отдельный сеанс: не умирает вместе с adb/ssh, из которых запущен
    start-stop-daemon -S -b -m -p "$LOOP" -x /bin/sh -- "$D/jarvisd.sh" loop
}

stop() {
    pids=""
    for f in "$LOOP" "$PID" "$VQE_PID"; do
        if [ -f "$f" ]; then
            p=$(cat "$f" 2>/dev/null)
            if [ -n "$p" ] && kill -0 "$p" 2>/dev/null; then
                kill "$p" 2>/dev/null
                pids="$pids $p"
            fi
        fi
    done
    if [ -n "$pids" ]; then
        i=0
        while [ "$i" -lt 5 ]; do
            alive=0
            for p in $pids; do
                if kill -0 "$p" 2>/dev/null; then
                    alive=1
                    break
                fi
            done
            [ "$alive" -eq 0 ] && break
            sleep 1
            i=$((i + 1))
        done
        killed=0
        for p in $pids; do
            if kill -0 "$p" 2>/dev/null; then
                kill -9 "$p" 2>/dev/null
                killed=1
            fi
        done
        [ "$killed" -eq 1 ] && sleep 1
    fi
    rm -f "$LOOP" "$PID" "$VQE_PID" "$RUN/port" "$RUN/rust.ready"
}

mic_state() {
    if [ -f "$NO_ALICE" ]; then
        if running "$VQE_PID"; then
            if [ -s "$RUN/mic.sock.seen" ]; then
                echo "подключён (jarvis-vqe)"
            else
                echo "jarvis-vqe запущен, звук не поступает"
            fi
        else
            echo "остановлен (jarvis-vqe)"
        fi
        return
    fi
    mounted "$LAUNCH" || { echo "хук не настроен"; return; }
    state="не загружен (нужна перезагрузка)"
    for p in /proc/[0-9]*; do
        [ -r "$p/cmdline" ] || continue
        if tr '\0' '\n' <"$p/cmdline" 2>/dev/null | awk -F/ '
            NR == 1 { maind = ($NF == "maind"); next }
            maind && /^--(platformd|cucumber)$/ { found = 1 }
            END { exit !found }
        '; then
            if grep -q 'vqe_tap\.so (deleted)' "$p/maps" 2>/dev/null; then
                echo "устарел (нужна перезагрузка)"
                return
            fi
            if grep -q 'vqe_tap\.so' "$p/maps" 2>/dev/null; then
                if [ -s "$RUN/mic.sock.seen" ]; then
                    state="подключён"
                else
                    state="хук загружен, но звук не поступает"
                fi
            fi
        fi
    done
    echo "$state"
}

case "$1" in
boot)
    [ -f "$D/disabled" ] && exit 0
    mkdir -p "$RUN"
    mic_on
    start
    ;;
start) start ;;
loop) loop ;;
stop)
    stop
    # /tmp живёт в памяти: при перезагрузке (rcK зовёт S98jarvisd stop) журнал иначе пропадает.
    [ -s "$LOG" ] && tail -c 524288 "$LOG" > "$D/jarvisd.prev.log" 2>/dev/null && sync
    ;;
restart) stop; start ;;
no-alice)
    case "$2" in
    on)
        touch "$NO_ALICE"
        echo "no-alice: on"
        ;;
    off)
        rm -f "$NO_ALICE"
        echo "no-alice: off"
        ;;
    status|"")
        [ -f "$NO_ALICE" ] && echo "on" || echo "off"
        ;;
    *)
        echo "usage: $0 no-alice on|off|status"
        exit 2
        ;;
    esac
    ;;
status)
    echo "jarvisd: $(running "$PID" && echo работает || echo остановлен) ($("$D/jarvisd" version 2>/dev/null))"
    [ -s "$RUN/port" ] && echo "панель: порт $(cat "$RUN/port" 2>/dev/null)"
    echo "no-alice: $([ -f "$NO_ALICE" ] && echo вкл || echo выкл) (jarvis-vqe: $(running "$VQE_PID" && echo работает || echo остановлен))"
    echo "микрофон: $(mic_state)"
    if [ -f "$D/disabled" ]; then
        echo "автозапуск: выключен"
    elif { [ -f /etc/init.d/S96jarvisd ] && [ -x /etc/init.d/S96jarvisd ]; } ||
         { [ -f "$INIT" ] && [ -x "$INIT" ]; }; then
        echo "автозапуск: включён"
    else
        echo "автозапуск: нет исполняемого скрипта YaJarvis в /etc/init.d"
    fi
    ;;
uninstall)
    stop
    touch "$D/disabled"
    while mounted "$LAUNCH"; do umount "$LAUNCH" || break; done
    mount -o remount,rw / 2>/dev/null
    rm -f "$INIT" /etc/init.d/S96jarvisd
    mount -o remount,ro / 2>/dev/null
    rm -rf "$D" "$RUN"
    sync
    reboot
    ;;
*) echo "usage: $0 boot|start|stop|restart|no-alice|status|uninstall"; exit 2 ;;
esac
