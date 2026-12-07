#!/bin/sh
# Удаление Kraken. Запускать от своего пользователя (пароль администратора спросит само):
#   /Applications/Kraken.app/Contents/Resources/uninstall.sh                # данные на диске сохраняются
#   /Applications/Kraken.app/Contents/Resources/uninstall.sh --delete-data  # и удалить все данные диска
# Без --delete-data хранилище и настройки остаются: повторная установка подхватит диск со всеми файлами.
set -u
set -o pipefail
PATH=/usr/bin:/bin:/usr/sbin:/sbin
# KRAKEN_UNINSTALL_* override the paths for tests only.
APP=${KRAKEN_UNINSTALL_APP:-/Applications/Kraken.app}
K=${KRAKEN_UNINSTALL_KRAKEN:-$APP/Contents/Resources/kraken}
LOGIN_LABEL=${KRAKEN_UNINSTALL_LOGIN_LABEL:-com.kraken.app}
DISK_LABEL=${KRAKEN_UNINSTALL_DISK_LABEL:-com.kraken.disk}
LAUNCHAGENTS=${KRAKEN_UNINSTALL_LAUNCHAGENTS:-$HOME/Library/LaunchAgents}
CONFIG_DIR=${KRAKEN_UNINSTALL_CONFIG_DIR:-$HOME/Library/Application Support/Kraken}
LOGS_DIR=${KRAKEN_UNINSTALL_LOGS_DIR:-$HOME/Library/Logs/Kraken}
KFS_BUNDLE=${KRAKEN_UNINSTALL_KFS_BUNDLE:-/Library/Filesystems/krakenfs.fs}
KFS_PLIST=${KRAKEN_UNINSTALL_KFS_PLIST:-/Library/LaunchDaemons/com.kraken.krakenfs.load.plist}
BOOT_DAEMON_USER=$(id -un)
BOOT_DAEMON_LABEL=${KRAKEN_UNINSTALL_BOOT_DAEMON_LABEL:-com.kraken.disk.$BOOT_DAEMON_USER}
BOOT_DAEMON_PLIST=${KRAKEN_UNINSTALL_BOOT_DAEMON_PLIST:-/Library/LaunchDaemons/$BOOT_DAEMON_LABEL.plist}
KFS_UNINSTALL="$APP/Contents/Resources/krakenfs/uninstall.sh"
DELETE=0
case "${1:-}" in
    --delete-data) DELETE=1 ;;
    "") ;;
    *) echo "использование: $0 [--delete-data]"; exit 2 ;;
esac
if [ "$(id -u)" = 0 ]; then
    echo "Запустите без sudo, от своего пользователя: диск и автозапуск принадлежат ему."
    exit 1
fi

canon_path() {
    _p="$1"
    [ -n "$_p" ] || return 0
    while [ "$_p" != "/" ] && [ "${_p%/}" != "$_p" ]; do
        _p="${_p%/}"
    done
    if [ -x /bin/realpath ]; then
        _r=$(/bin/realpath "$_p" 2>/dev/null || true)
        if [ -n "$_r" ]; then
            printf '%s\n' "$_r"
            return 0
        fi
    fi
    if [ -d "$_p" ]; then
        _r=$(cd -P -- "$_p" 2>/dev/null && pwd -P || true)
        if [ -n "$_r" ]; then
            printf '%s\n' "$_r"
            return 0
        fi
    fi
    _dir=$(dirname "$_p")
    _base=$(basename "$_p")
    if [ -d "$_dir" ]; then
        _r=$(cd -P -- "$_dir" 2>/dev/null && pwd -P || true)
        if [ -n "$_r" ]; then
            if [ "$_r" = "/" ]; then
                printf '/%s\n' "$_base"
            else
                printf '%s/%s\n' "$_r" "$_base"
            fi
            return 0
        fi
    fi
    printf '%s\n' "$_p"
}

unmount_if_mounted() {
    _m="$1"
    _allow_sudo="${2:-0}"
    [ -n "$_m" ] || return 0
    _mounts=$(mount 2>/dev/null || true)
    if printf '%s\n' "$_mounts" | grep -Fq " on $_m ("; then
        umount "$_m" 2>/dev/null || diskutil unmount "$_m" >/dev/null 2>&1 || true
        if [ "$_allow_sudo" = 1 ]; then
            _mounts=$(mount 2>/dev/null || true)
            if printf '%s\n' "$_mounts" | grep -Fq " on $_m ("; then
                sudo umount "$_m" 2>/dev/null || sudo diskutil unmount "$_m" >/dev/null 2>&1 || true
            fi
        fi
    fi
}

kraken_nfs_active() {
    pgrep -f '(^|/)kraken-nfs( |$)' >/dev/null 2>&1 || return 1
    _ps=$(ps -ax -o command= 2>/dev/null || true)
    _nfs=$(printf '%s\n' "$_ps" | grep -E '(^|/)kraken-nfs( |$)' || true)
    [ -n "$_nfs" ] || return 1
    if [ -n "$STORE_CANON" ] || [ -n "$STORE" ]; then
        if [ -n "$STORE_CANON" ] && printf '%s\n' "$_nfs" | grep -Fq -- "$STORE_CANON"; then
            return 0
        fi
        if [ -n "$STORE" ] && printf '%s\n' "$_nfs" | grep -Fq -- "$STORE"; then
            return 0
        fi
        return 1
    fi
    # When disk.toml is missing, refuse in production mode if any kraken-nfs is still running
    # (in isolated KRAKEN_UNINSTALL_APP test mode with no store, do not match the host's live daemon).
    if [ -z "${KRAKEN_UNINSTALL_APP:-}" ]; then
        return 0
    fi
    return 1
}

wait_disk_stopped() {
    _uid=$(id -u)
    _i=0
    while [ "$_i" -lt 30 ]; do
        _busy=0
        if launchctl print "gui/$_uid/$DISK_LABEL" >/dev/null 2>&1; then
            _busy=1
        fi
        if [ "${HAD_BOOT_DAEMON:-0}" = 1 ] && launchctl print "system/$BOOT_DAEMON_LABEL" >/dev/null 2>&1; then
            _busy=1
        fi
        if kraken_nfs_active; then
            _busy=1
        fi
        [ "$_busy" -eq 0 ] && return 0
        sleep 0.5
        _i=$((_i + 1))
    done
    return 1
}

STORE=""
MNT=""
if [ -x "$K" ]; then
    STATUS=$("$K" disk status --json 2>/dev/null || true)
    STORE=$(printf '%s' "$STATUS" | plutil -extract store raw -o - - 2>/dev/null || true)
    MNT=$(printf '%s' "$STATUS" | plutil -extract mountpoint raw -o - - 2>/dev/null || true)
elif [ -f "$CONFIG_DIR/disk.toml" ]; then
    STORE=$(sed -n 's/^[[:space:]]*store[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "$CONFIG_DIR/disk.toml" | head -1)
    MNT=$(sed -n 's/^[[:space:]]*mountpoint[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "$CONFIG_DIR/disk.toml" | head -1)
    case "$STORE" in "~/"*) STORE="$HOME/${STORE#~/}" ;; esac
    case "$MNT" in "~/"*) MNT="$HOME/${MNT#~/}" ;; esac
fi
STORE_CANON=$(canon_path "$STORE")
MNT_CANON=$(canon_path "$MNT")

if [ $DELETE = 1 ]; then
    echo "ВНИМАНИЕ: будут безвозвратно удалены ВСЕ файлы, лежащие на Kraken Disk${STORE:+ (хранилище $STORE)}."
    printf 'Введите yes, чтобы продолжить: '
    read -r ANSWER
    [ "$ANSWER" = yes ] || { echo "Отменено, ничего не изменено."; exit 1; }
fi

echo "1/5 Останавливаю Kraken Disk и снимаю его службу (закройте программы, открытые с диска)"
UNINSTALL_RC=0
HAD_BOOT_DAEMON=0
if [ -n "${KRAKEN_UNINSTALL_APP:-}" ] && [ -z "${KRAKEN_UNINSTALL_BOOT_DAEMON_PLIST:-}" ]; then
    :
elif [ -e "$BOOT_DAEMON_PLIST" ]; then
    HAD_BOOT_DAEMON=1
    echo "    удаляю системную службу автозапуска $BOOT_DAEMON_LABEL (нужен пароль администратора)"
    if [ -x "$K" ]; then
        sudo "$K" --config "$CONFIG_DIR/disk.toml" disk boot-daemon uninstall --user "$BOOT_DAEMON_USER" 2>&1 | sed 's/^/    /' || UNINSTALL_RC=$?
    else
        unmount_if_mounted "$MNT_CANON" 1
        sudo launchctl bootout "system/$BOOT_DAEMON_LABEL" 2>/dev/null || true
        sudo rm -f "$BOOT_DAEMON_PLIST" || UNINSTALL_RC=$?
    fi
fi
if [ -x "$K" ]; then
    "$K" disk uninstall 2>&1 | sed 's/^/    /' || UNINSTALL_RC=$?
else
    echo "    приложение не найдено в $APP — снимаю службу диска и бинари вручную"
    unmount_if_mounted "$MNT_CANON" "$HAD_BOOT_DAEMON"
    launchctl bootout "gui/$(id -u)/$DISK_LABEL" 2>/dev/null || true
    rm -f "$LAUNCHAGENTS/$DISK_LABEL.plist"
    if ! wait_disk_stopped; then
        echo "    ПРЕДУПРЕЖДЕНИЕ: служба диска или kraken-nfs не остановились за 15 с" >&2
        UNINSTALL_RC=1
    fi
    unmount_if_mounted "$MNT_CANON" "$HAD_BOOT_DAEMON"
    if [ "$UNINSTALL_RC" -eq 0 ]; then
        rm -rf "$CONFIG_DIR/bin"
    fi
fi

echo "2/5 Убираю автозапуск и закрываю приложение"
launchctl bootout "gui/$(id -u)/$LOGIN_LABEL" 2>/dev/null || true
rm -f "$LAUNCHAGENTS/$LOGIN_LABEL.plist"
APP_PATTERN="^$APP/Contents/MacOS/Kraken( |$)"
if pkill -TERM -f "$APP_PATTERN" 2>/dev/null; then
    i=0
    while [ "$i" -lt 30 ]; do
        pgrep -f "$APP_PATTERN" >/dev/null 2>&1 || break
        sleep 0.1
        i=$((i + 1))
    done
    if pgrep -f "$APP_PATTERN" >/dev/null 2>&1; then
        pkill -KILL -f "$APP_PATTERN" 2>/dev/null || true
        i=0
        while [ "$i" -lt 10 ]; do
            pgrep -f "$APP_PATTERN" >/dev/null 2>&1 || break
            sleep 0.1
            i=$((i + 1))
        done
    fi
fi

echo "3/5 Удаляю расширение ядра KrakenFS (если установлено)"
if [ -n "${KRAKEN_UNINSTALL_APP:-}" ] && [ -z "${KRAKEN_UNINSTALL_KFS_BUNDLE:-}" ]; then
    echo "    тестовый режим: системный KrakenFS не трогается"
elif [ -e "$KFS_BUNDLE" ] || [ -e "$KFS_PLIST" ]; then
    echo "    (нужен пароль администратора)"
    sudo launchctl bootout system/com.kraken.krakenfs.load 2>/dev/null || true
    if [ -x "$KFS_UNINSTALL" ]; then
        sudo "$KFS_UNINSTALL" 2>&1 | sed 's/^/    /' || echo "    не удалось полностью удалить KrakenFS (см. выше; при необходимости выполните вручную через sudo)"
    else
        sudo kmutil unload -b com.kraken.filesystems.krakenfs 2>/dev/null || true
        sudo rm -f "$KFS_PLIST"
        sudo rm -rf "$KFS_BUNDLE"
    fi
else
    echo "    не установлено"
fi

echo "4/5 Удаляю $APP"
if [ -d "$APP" ]; then
    if [ -w "$(dirname "$APP")" ] && [ -w "$APP" ]; then rm -rf "$APP"; else echo "    (нужен пароль администратора)"; sudo rm -rf "$APP"; fi
fi
if [ -z "${KRAKEN_UNINSTALL_APP:-}" ]; then
    pkgutil --pkg-info com.kraken.pkg >/dev/null 2>&1 && sudo pkgutil --forget com.kraken.pkg >/dev/null || true
fi

echo "5/5 Данные"
if [ $DELETE = 1 ]; then
    if [ "$UNINSTALL_RC" -ne 0 ]; then
        echo "ОШИБКА: остановка Kraken Disk завершилась с кодом $UNINSTALL_RC — данные НЕ удалены для безопасности." >&2
        exit 1
    fi
    MNT_CANON=$(canon_path "$MNT")
    STORE_CANON=$(canon_path "$STORE")
    MOUNTS=$(mount 2>/dev/null || true)
    if [ -n "$MNT_CANON" ]; then
        if printf '%s\n' "$MOUNTS" | grep -Fq " on $MNT_CANON ("; then
            echo "ОШИБКА: том $MNT_CANON всё ещё смонтирован — данные НЕ удалены. Отмонтируйте том и повторите." >&2
            exit 1
        fi
    fi
    if [ -n "$MNT" ] && [ "$MNT" != "$MNT_CANON" ]; then
        if printf '%s\n' "$MOUNTS" | grep -Fq " on $MNT ("; then
            echo "ОШИБКА: том $MNT всё ещё смонтирован — данные НЕ удалены. Отмонтируйте том и повторите." >&2
            exit 1
        fi
    fi
    if [ -z "${KRAKEN_UNINSTALL_APP:-}" ]; then
        if printf '%s\n' "$MOUNTS" | grep -Fq '(krakenfs'; then
            echo "ОШИБКА: обнаружен активный том krakenfs — данные НЕ удалены. Отмонтируйте том и повторите." >&2
            exit 1
        fi
    fi
    if kraken_nfs_active; then
        echo "ОШИБКА: процесс kraken-nfs всё ещё активен — данные НЕ удалены. Остановите службу диска и повторите." >&2
        exit 1
    fi
    STAGING="$CONFIG_DIR/staging"
    if [ -d "$STAGING" ] && [ -n "$(ls -A "$STAGING" 2>/dev/null)" ]; then
        echo "    найдены отложенные папки в $STAGING — пробую вернуть их на место"
        for marker in "$STAGING"/*.orig; do
            [ -f "$marker" ] || continue
            tmp="${marker%.orig}"
            orig=$(cat "$marker" 2>/dev/null || true)
            if [ ! -e "$tmp" ] && [ ! -L "$tmp" ]; then
                rm -f "$marker"
            elif [ -n "$orig" ] && [ ! -L "$orig" ] && [ ! -e "$orig" ]; then
                mv "$tmp" "$orig" && rm -f "$marker" && echo "    возвращено: $orig"
            fi
        done
        if [ -n "$(ls -A "$STAGING" 2>/dev/null)" ]; then
            echo "ОШИБКА: в $STAGING остались невозвращённые файлы — $CONFIG_DIR НЕ удалён." >&2
            exit 1
        fi
    fi
    [ -n "$MNT" ] && [ -d "$MNT" ] && rmdir "$MNT" 2>/dev/null || true
    [ -n "$STORE" ] && [ -f "$STORE/kraken.redb" ] && rm -rf "$STORE" && echo "    удалено хранилище $STORE"
    rm -rf "$CONFIG_DIR" "$LOGS_DIR"
    echo "    удалены настройки и журналы"
else
    echo "    сохранены: ${STORE:-~/Library/Kraken/Disk} и $CONFIG_DIR"
fi
echo "Kraken удалён."
