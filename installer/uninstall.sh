#!/bin/sh
# Удаление Kraken. Запускать от своего пользователя (пароль администратора спросит само):
#   /Applications/Kraken.app/Contents/Resources/uninstall.sh                # данные на диске сохраняются
#   /Applications/Kraken.app/Contents/Resources/uninstall.sh --delete-data  # и удалить все данные диска
# Без --delete-data хранилище и настройки остаются: повторная установка подхватит диск со всеми файлами.
set -u
PATH=/usr/bin:/bin:/usr/sbin:/sbin
# KRAKEN_UNINSTALL_* override the paths for tests only.
APP=${KRAKEN_UNINSTALL_APP:-/Applications/Kraken.app}
K=${KRAKEN_UNINSTALL_KRAKEN:-$APP/Contents/Resources/kraken}
LOGIN_LABEL=${KRAKEN_UNINSTALL_LOGIN_LABEL:-com.kraken.app}
LAUNCHAGENTS=${KRAKEN_UNINSTALL_LAUNCHAGENTS:-$HOME/Library/LaunchAgents}
CONFIG_DIR=${KRAKEN_UNINSTALL_CONFIG_DIR:-$HOME/Library/Application Support/Kraken}
LOGS_DIR=${KRAKEN_UNINSTALL_LOGS_DIR:-$HOME/Library/Logs/Kraken}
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

STORE=""
if [ -x "$K" ]; then
    STATUS=$("$K" disk status --json 2>/dev/null)
    STORE=$(printf '%s' "$STATUS" | plutil -extract store raw -o - - 2>/dev/null)
    MNT=$(printf '%s' "$STATUS" | plutil -extract mountpoint raw -o - - 2>/dev/null)
fi

if [ $DELETE = 1 ]; then
    echo "ВНИМАНИЕ: будут безвозвратно удалены ВСЕ файлы, лежащие на Kraken Disk${STORE:+ (хранилище $STORE)}."
    printf 'Введите yes, чтобы продолжить: '
    read -r ANSWER
    [ "$ANSWER" = yes ] || { echo "Отменено, ничего не изменено."; exit 1; }
fi

echo "1/4 Останавливаю Kraken Disk и снимаю его службу (закройте программы, открытые с диска)"
if [ -x "$K" ]; then
    "$K" disk uninstall 2>&1 | sed 's/^/    /'
else
    echo "    приложение не найдено в $APP — служба пропущена"
fi

echo "2/4 Убираю автозапуск и закрываю приложение"
launchctl bootout "gui/$(id -u)/$LOGIN_LABEL" 2>/dev/null
rm -f "$LAUNCHAGENTS/$LOGIN_LABEL.plist"
pkill -TERM -f "^$APP/Contents/MacOS/Kraken( |$)" 2>/dev/null

echo "3/4 Удаляю $APP"
if [ -d "$APP" ]; then
    if [ -w "$(dirname "$APP")" ] && [ -w "$APP" ]; then rm -rf "$APP"; else echo "    (нужен пароль администратора)"; sudo rm -rf "$APP"; fi
fi
pkgutil --pkg-info com.kraken.pkg >/dev/null 2>&1 && sudo pkgutil --forget com.kraken.pkg >/dev/null

echo "4/4 Данные"
if [ $DELETE = 1 ]; then
    [ -n "${MNT:-}" ] && [ -d "$MNT" ] && rmdir "$MNT" 2>/dev/null
    [ -n "$STORE" ] && [ -f "$STORE/kraken.redb" ] && rm -rf "$STORE" && echo "    удалено хранилище $STORE"
    rm -rf "$CONFIG_DIR" "$LOGS_DIR"
    echo "    удалены настройки и журналы"
else
    echo "    сохранены: ${STORE:-~/Library/Kraken/Disk} и $CONFIG_DIR"
fi
echo "Kraken удалён."
