# Kraken

Сжатие и дедупликация данных на Mac (Apple Silicon): меньше места на SSD при нативной скорости доступа, а для крупных сжимаемых данных — быстрее самого SSD.

- **Итоговое состояние, результаты и как пользоваться: [docs/STATUS.md](docs/STATUS.md)**
- Архитектура, решения и риски: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)
- Все замеры и методика: [docs/BENCHMARKS.md](docs/BENCHMARKS.md)

## Kraken Disk — как пользоваться

**Установка:** двойной щелчок по `dist/Kraken-0.4.0.pkg` (собрать: `installer/build-pkg.sh`). Установщик кладёт Kraken в «Программы», создаёт «Kraken Disk» (`~/Kraken Disk`), включает автозапуск и открывает диск в Finder; обновление тем же способом сохраняет все файлы. Удаление: `/Applications/Kraken.app/Contents/Resources/uninstall.sh`.

Дальше это просто диск в Finder. Перетащили файлы или программу — они сжимаются и дедуплицируются прямо во время копирования (каждый файл — через ~0.1–1 с после того, как скопирован, большие — по ходу записи), в любом профиле; копирование обратно, открытие файлов и запуск программ — как с обычного диска. В значке Kraken в строке меню — профиль, статистика, карта диска и **Free Up Space…**: поиск по всему Mac того, что сожмётся на диске (с оценкой, во сколько раз и сколько места освободится), и перенос выбранного с проверкой и символической ссылкой на старом месте. Подробно: [docs/USAGE.md](docs/USAGE.md).

## Что уже работает

| Уровень | Для чего | Результат на этом Mac |
|---|---|---|
| **Tier 1 — `apfs-optimize`** | программы и любые редко меняемые файлы на обычном APFS; распаковывает ядро | Office + VS Code: 8.96 → 2.29 ГБ (**3.92×**); программы запускаются, подписи валидны; 47 тыс. файлов — 110% от несжатого; **4 больших файла параллельно — 14 ГБ/с, в 2.2 раза быстрее SSD** |
| **Tier 2 — движок `kraken`** | игры, ассеты, модели, датасеты, архивы | Office: 7.09 → 1.73 ГБ (**4.09×**); ассет игры: **9.9 ГБ/с** последовательно и **20 ГБ/с** пакетно против 5.5 ГБ/с у SSD |
| **Tier 3 — виртуальный том с записью**: `nfs/kraken-nfs` (NFS-loopback, **без kext**); `fuse/kraken_fuse` — read-only запасной путь через macFUSE-kext | обычный том в Finder: пишем нативно в горячий слой, фоновое запечатывание в сжатое хранилище | mmap, exec, `codesign --deep --strict` работают; чтение больших файлов 4.6–6.7 ГБ/с (APFS 6.3); запись 2.1 ГБ/с (APFS 4.9); мелкие файлы на запись в 13–21 раз медленнее APFS (NFS-клиент); `kill -9` сервера — без потерь подтверждённого |
| **Фоновая служба Tier 1** — `kraken service` | сжимает выбранные папки по расписанию, только от сети и в простое | Word.app: 1.65 ГБ экономии за 82 с; повторный прогон 2.2 с; LaunchAgent устанавливается/снимается без следов |

GPU и NPU намеренно не используются: декодер LZ4 на Metal написан и измерен — 61 ГБ/с против 84 ГБ/с на 12 P-ядрах при SSD 5.5 ГБ/с (ARCHITECTURE §1.2).

- Проект «виртуального раздела» (горячий/холодный слои, бюджет RAM, дедуп-таблица, отказоустойчивость): [docs/VOLUME-DESIGN.md](docs/VOLUME-DESIGN.md)
- Как монтировать без платной подписки (FSKit / kext / NFS / DriverKit): [docs/PLATFORM-OPTIONS.md](docs/PLATFORM-OPTIONS.md)
- Версия с собственным kext (SIP частично снижен), медиа и видео на лету, инструкция по SIP: [docs/MAX-VERSION.md](docs/MAX-VERSION.md)

## Сборка

```sh
cd core
cargo build --release          # бинарь: core/target/release/kraken
cargo test --release           # кодеки, движок (включая порчу данных), оптимизатор APFS
```

## Tier 1: сжатие и дедуп на месте

По умолчанию выполняется **только пробный прогон**: команда показывает экономию и ничего не меняет.

```sh
kraken apfs-optimize ~/Games/SomeGame.app                  # оценка
kraken apfs-optimize ~/Games/SomeGame.app --apply          # применить (auto: LZBITMAP ≥ 1 МиБ, LZFSE ниже)
kraken apfs-optimize DIR --apply --dc-codec lzfse          # только формат Apple по умолчанию
kraken apfs-optimize DIR --apply --min-age 30 --exclude "*.sqlite*" --exclude "*/Caches/*"   # для фонового запуска
kraken apfs-decompress DIR --apply                         # откат
```

Каждый файл заменяется только после того, как ядро прочитало новую версию и её BLAKE3 совпал с оригиналом. Замена атомарная, метаданные сохраняются. Для файлов root (например, /Applications) нужен `sudo`. **Перед первым применением к системным каталогам сделайте резервную копию Time Machine.**

## Tier 2: хранилище

```sh
kraken init ~/KrakenStore
kraken --profile max import ~/KrakenStore ~/Datasets/imagenet --name imagenet
kraken check ~/KrakenStore ~/Datasets/imagenet --name imagenet   # побайтовая сверка
kraken scrub ~/KrakenStore                                        # проверка всех чанков
kraken stats ~/KrakenStore
kraken cat ~/KrakenStore /imagenet/train/n01440764/img.JPEG > out.jpg
kraken rebuild-index ~/KrakenStore      # восстановление таблицы чанков из сегментов
kraken snapshot ~/KrakenStore           # мгновенный CoW-снимок БД метаданных
kraken seal ~/KrakenStore               # запечатать все горячие файлы сейчас
kraken fsck ~/KrakenStore               # проверка namespace + scrub всех чанков
kraken compact ~/KrakenStore            # вернуть место от удалённых данных (мусор в сегментах)
kraken train-dicts ~/KrakenStore ~/SampleTree   # словари zstd для мелких файлов (−14…−28%)
```

## Фоновая служба Tier 1

```sh
kraken service config --init            # ~/Library/Application Support/Kraken/tier1.toml — впишите папки
kraken service run-once --dry-run       # что будет сделано
kraken service install                  # LaunchAgent: по расписанию, только от сети, в простое
kraken service status
```

## Tier 3: смонтировать как том (с записью)

Без kext и без подписки — NFS-loopback (рекомендуется):

```sh
(cd nfs && cargo build --release)
nfs/target/release/kraken-nfs ~/KrakenStore --port 11111 &
mkdir -p ~/KrakenVol
mount_nfs -o vers=3,tcp,port=11111,mountport=11111,nolocks,soft,rsize=1048576,readahead=32,rdirplus 127.0.0.1:/ ~/KrakenVol
open ~/KrakenVol          # umount ~/KrakenVol для отключения; kraken-nfs завершать SIGTERM/SIGINT
```

Читайте и пишите как на обычный диск. Новые файлы лежат в горячем слое (обычные файлы), sealer сжимает и дедуплицирует их в реальном времени (через `commit_grace` 100 мс после COMMIT клиента или 1 с без записи; файлы больше 1 ГиБ — потоком во время записи); несжимаемые куски хранятся Raw. Через macFUSE-kext (read-only, нужен macFUSE):

```sh
./fuse/build.sh
mkdir -p ~/KrakenVol
KRAKEN_PROFILE=max fuse/kraken_fuse ~/KrakenStore ~/KrakenVol -o ro,kernel_cache,noappledouble,local,volname=Kraken
open ~/KrakenVol          # обычный том в Finder; umount ~/KrakenVol для отключения
```

Не используйте `-o blocksize=…` больше 64 КБ: в macFUSE 5.0.5 это ломает mmap (см. BENCHMARKS).

Профили: `--profile max | balanced | eco`. Переопределения: `--codec lz4|zstd-N`, `--threads N`, `--cache-mb N`.

## Структура

```
core/src/codec.rs     кодеки + энтропийный фильтр
core/src/segment.rs   формат записей, сегменты, пакетное выровненное чтение
core/src/meta.rs      схема метаданных (redb)
core/src/store.rs     импорт (CDC, дедуп, атомарная публикация), read_at/readahead, scrub
core/src/profile.rs   профили ресурсов (потоки, QoS, кэш)
core/src/apfs.rs      Tier 1: clonefile + decmpfs с проверкой через ядро
core/src/ffi.rs       C ABI пути чтения для файловых front-end'ов
core/tests/           интеграционные тесты (в т.ч. порча данных, восстановление индекса)
nfs/                  read-only NFSv3-loopback front-end (Tier 3, без kext; vendored nfsserve с 2 правками)
fuse/                 read-only macFUSE front-ends (Tier 3, kext): kraken_fuse.c (high-level), kraken_ll.c (low-level)
bench/                C-бенчмарки SSD, кодеков, дедупа; Metal-декодер LZ4 (gpu_lz4.m)
```

## Приложение в меню-баре — `app/Kraken.app`

Приложение только показывает Kraken Disk и даёт выбрать профиль; всю работу делает сам диск (`kraken disk`: LaunchAgent поднимает сервер и монтирует том при входе, сжатие, дедуп, проверка целостности и сборка мусора идут в фоне). Меню целиком:

```
● Kraken Disk · mounted · 1.5 GB stored as 532 MB (2.89×)
Open Disk            ⌘O   (до настройки — «Set Up Disk…»; если диск остановлен — запускает его и открывает)
Statistics…          ⌘I   логический объём, на SSD, сэкономлено, коэффициент, файлы, ещё не сжато,
                          можно освободить, последняя проверка целостности, здоровье, профиль (обновляется раз в 5 с)
Profile ▸                 Auto / Maximum performance / Balanced / Economy (с пояснением под каждым)
Preferences…         ⌘,   место и имя диска («Change…» = повторный setup), профиль, «Start Kraken at login»
Quit Kraken          ⌘Q   диск остаётся смонтированным — его обслуживает собственный LaunchAgent
```

Первый запуск (конфигурации нет): окно «Create your Kraken Disk» — место (по умолчанию `~/Library/Kraken/Disk`), имя («Kraken Disk»), профиль и одна кнопка «Create Disk», которая запускает `kraken disk setup --store … --name … --profile …`, показывает ход, регистрирует автозапуск приложения (`~/Library/LaunchAgents/com.kraken.app.plist` → `open -g -a Kraken.app`, выключается в Preferences), ждёт монтирования и открывает диск в Finder. До нажатия окно пишет, что именно будет установлено. Больше приложение систему не меняет.

Все вызовы CLI — подпроцессы вне главного потока; `kraken disk status --json` опрашивается каждые 5 с, пока открыто меню или статистика, иначе раз в минуту. CLI без команды `disk` показывается как «not set up» с пояснением.

```sh
app/build.sh                 # swiftc → app/Kraken.app (ad-hoc подпись); --bundle-cli кладёт kraken и kraken-nfs внутрь бандла
open app/Kraken.app
```

Скорость работы с диском — VS Code 1.137 (1.52 GB, 2784 файла, на диске сжат 2.89×), M4 Max. Диск — настоящий `kraken disk` (с `noatime`, профиль max); «холодно» для диска = `kraken disk stop` + `start`, для APFS = та же копия с вытесненным кэшем страниц; окно = время от `open` до появления окна:

| | APFS | Kraken Disk |
|---|---|---|
| `ditto` копия с диска на APFS, холодно | 2.2–2.5 с (620–690 MB/s) | 5.0–5.4 с (290–310 MB/s) от батареи; 3.7–4.5 с (340–410 MB/s) от сети |
| то же, тепло | 1.1–1.2 с | 1.8–2.1 с |
| окно VS Code появилось, холодно | 0.67–0.75 с (новая копия приложения: 4.9–5.6 с) | 3.3–3.6 с (один раз 7.4 с) |
| то же, тепло | 0.37–0.44 с | 0.38 с (без `noatime` было 0.48 с … 3.1 с) |
| `Code cli.js --version`, холодно / тепло | 0.30 / 0.07 с | 2.9–3.0 / 0.06 с |
| `codesign --verify --deep --strict`, холодно / тепло | 1.33 / 1.17 с | 2.8 / 1.4 с |

Где диск медленнее и почему: (1) первый запуск программы после каждого монтирования (т. е. после входа в систему) на ~2.5 с дольше — macOS заново проверяет подпись/Gatekeeper у исполняемых файлов на новом NFS-монтировании; сам холодный ввод-вывод добавляет лишь ~0.1 с (перезапуск сервера без перемонтирования: 0.40 с против 0.30 с на APFS); на APFS та же проверка стоит 4–5 с, но один раз на копию. Тёплые запуски — как на APFS. (2) Без `noatime` клиент NFS слал сотни SETATTR(atime) на каждый запуск (тёплые запуски скакали до 3 с) — теперь `kraken disk` монтирует с `noatime`. (3) Копирование и `codesign` упираются в метаданные NFS и в распаковку одним потоком: `ditto` на NFSv3 без xattr создаёт `._*`-файл на каждый файл с расширенными атрибутами (+3789 файлов у VS Code; в «Files» статистики они не считаются, в JSON — отдельное поле `appledouble_files`), и все они читаются обратно при копировании.

Скриншоты: `app/screenshots/`.

## Лицензия

Исходный код Kraken распространяется под лицензией **Apache License 2.0** (см. [LICENSE](LICENSE)). Код расширения ядра в `kext/` сохраняет исходные лицензии (BSD / APSL-2.0), указанные в [kext/NOTICE](kext/NOTICE) и [kext/LICENSE.osxfuse.txt](kext/LICENSE.osxfuse.txt).

Программное обеспечение предоставляется **«КАК ЕСТЬ» (`AS IS`)**, без каких-либо явных или подразумеваемых гарантий; авторы не несут ответственности за потерю данных или любой иной ущерб, возникший в результате использования (подробнее — разделы 7 и 8 [LICENSE](LICENSE)). Перед применением к важным или системным каталогам всегда делайте резервную копию.
