# Что на этом Mac стоит перенести на Kraken Disk

```sh
(cd core && cargo build --release --example estimate)
python3 bench/mac-scan/sizes.py /tmp/sizes.json                 # размеры всех доступных папок/программ (du), ~5–10 мин
mkdir -p /tmp/scan && mv /tmp/sizes.json /tmp/scan/ && python3 bench/mac-scan/verdicts.py /tmp/scan   # оценка сжатия + вердикт для всего >= 300 МБ
python3 bench/mac-scan/breakdown.py ~/Desktop/some-big-folder     # разбивка крупной папки по подпапкам
```

Оценка — `core/examples/estimate.rs`: выборка по байтам (96–320 точек по 1 МБ), тот же конвейер, что на диске (CDC, дедуп в выборке, zstd-3 с контентными преобразованиями). Калибровка: VS Code — оценка 2.66×, на диске фактически 2.89× (оценка осторожнее, повторы между файлами видит частично).
