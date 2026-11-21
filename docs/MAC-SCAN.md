# Что на этом Mac можно сжать, перенеся на Kraken Disk (скан 25 сентября 2026)

Просканировано всё доступное: программы, домашние папки, `~/Library`, `/Users/Shared`, `/opt`, `/Library/Developer` — 187 элементов ≥ 300 МБ, 800 ГБ. Оценка сжатия — по выборке через тот же конвейер, что на диске (`bench/mac-scan`).

| Вердикт | Элементов | Объём | Экономия при переносе |
|---|---|---|---|
| можно переносить | 102 | 458.5 ГБ | 115.0 ГБ |
| с осторожностью | 63 | 201.8 ГБ | 96.1 ГБ |
| кэши — лучше очистить | 13 | 108.8 ГБ | 36.8 ГБ |
| нельзя | 9 | 30.9 ГБ | 17.1 ГБ |

## Все элементы по экономии

| Экономия | Размер | Сжатие | Вердикт | Что | Почему |
|---|---|---|---|---|---|
| 39.0 ГБ | 85.5 ГБ | 1.84× | можно переносить | `~/Desktop/what-to-do` | your files |
| 23.2 ГБ | 79.7 ГБ | 1.41× | кэши — лучше очистить | `~/.cache` | cache: rebuilt on demand — clearing frees the full size |
| 13.7 ГБ | 99.2 ГБ | 1.16× | можно переносить | `~/Desktop/realworld` | your files |
| 11.8 ГБ | 11.8 ГБ | 209.93× | нельзя | `~/Library/Containers/com.docker.docker` | sandboxed app data (macOS manages the path) |
| 11.1 ГБ | 21.0 ГБ | 2.11× | с осторожностью | `/Library/Developer/CoreSimulator` | app data: only with the app closed and a symlink back |
| 10.9 ГБ | 18.2 ГБ | 2.50× | с осторожностью | `/opt/homebrew` | toolchain / package manager: paths are hard-coded |
| 9.7 ГБ | 20.5 ГБ | 1.90× | с осторожностью | `~/Parallels/Windows 11.pvm` | virtual machine: fine as an archive, slow if run from the disk |
| 8.1 ГБ | 11.4 ГБ | 3.41× | кэши — лучше очистить | `~/Library/Caches/vscode-cpptools` | cache: rebuilt on demand — clearing frees the full size |
| 6.2 ГБ | 6.8 ГБ | 9.91× | с осторожностью | `~/.lima` | hidden tool data |
| 6.0 ГБ | 9.7 ГБ | 2.62× | с осторожностью | `/opt/miniconda3` | toolchain / package manager: paths are hard-coded |
| 5.6 ГБ | 10.8 ГБ | 2.10× | можно переносить | `/Applications/Unity` | application folder (move the whole folder; KiCad/Unity/Autodesk already run from the disk) |
| 5.2 ГБ | 14.1 ГБ | 1.58× | можно переносить | `~/Desktop/Wr` | your files |
| 5.1 ГБ | 10.1 ГБ | 2.00× | можно переносить | `~/Desktop/G` | your files |
| 5.0 ГБ | 7.8 ГБ | 2.76× | с осторожностью | `~/.platformio` | hidden tool data |
| 4.5 ГБ | 6.1 ГБ | 3.84× | с осторожностью | `~/Library/Developer/Xcode` | app data: only with the app closed and a symlink back |
| 3.6 ГБ | 4.6 ГБ | 4.61× | можно переносить | `/Users/Shared/Library` | your files |
| 3.5 ГБ | 5.8 ГБ | 2.52× | можно переносить | `~/pinokio` | your files |
| 3.4 ГБ | 4.1 ГБ | 5.59× | нельзя | `~/Library/Containers/com.apple.CoreDevice.CoreDeviceService` | sandboxed app data (macOS manages the path) |
| 3.2 ГБ | 6.1 ГБ | 2.06× | можно переносить | `/Applications/Adobe Photoshop 2025` | application folder (move the whole folder; KiCad/Unity/Autodesk already run from the disk) |
| 3.2 ГБ | 5.8 ГБ | 2.18× | с осторожностью | `~/.gemini` | hidden tool data |
| 2.8 ГБ | 8.5 ГБ | 1.50× | с осторожностью | `~/Library/Application Support/Google` | app data: only with the app closed and a symlink back |
| 2.8 ГБ | 5.0 ГБ | 2.33× | кэши — лучше очистить | `~/.npm` | cache: rebuilt on demand — clearing frees the full size |
| 2.8 ГБ | 4.0 ГБ | 3.28× | с осторожностью | `/Applications/Xcode.app` | App Store app: updates expect it in /Applications |
| 2.5 ГБ | 11.3 ГБ | 1.29× | с осторожностью | `~/Library/Application Support/Code` | app data: only with the app closed and a symlink back |
| 2.5 ГБ | 4.0 ГБ | 2.78× | с осторожностью | `~/.lmstudio` | hidden tool data |
| 2.3 ГБ | 6.0 ГБ | 1.63× | с осторожностью | `~/Library/Application Support/CrossOver` | app data: only with the app closed and a symlink back |
| 2.1 ГБ | 2.9 ГБ | 3.74× | с осторожностью | `~/.rustup` | toolchain / package manager: paths are hard-coded |
| 1.8 ГБ | 4.6 ГБ | 1.66× | можно переносить | `~/Library/Android/sdk` | your files |
| 1.8 ГБ | 3.3 ГБ | 2.21× | можно переносить | `~/Documents/UnityProjects` | your files |
| 1.8 ГБ | 2.8 ГБ | 2.66× | с осторожностью | `~/.vscode` | hidden tool data |
| 1.6 ГБ | 6.3 ГБ | 1.34× | с осторожностью | `~/Library/Application Support/tlauncher` | app data: only with the app closed and a symlink back |
| 1.6 ГБ | 2.4 ГБ | 2.93× | с осторожностью | `/Applications/Docker.app` | installs a system extension / privileged helper: re-approve or reinstall after moving |
| 1.5 ГБ | 3.1 ГБ | 1.98× | можно переносить | `/Applications/Android Studio.app` | application |
| 1.5 ГБ | 4.1 ГБ | 1.57× | с осторожностью | `/Library/Application Support/iZotope` | app data: only with the app closed and a symlink back |
| 1.5 ГБ | 2.8 ГБ | 2.16× | с осторожностью | `~/.codex` | hidden tool data |
| 1.4 ГБ | 2.5 ГБ | 2.27× | можно переносить | `/Applications/Microsoft Excel.app` | application |
| 1.4 ГБ | 70.8 ГБ | 1.02× | можно переносить | `/Applications/Cyberpunk 2077` | application folder (move the whole folder; KiCad/Unity/Autodesk already run from the disk) |
| 1.4 ГБ | 2.2 ГБ | 2.70× | с осторожностью | `/Library/Application Support/Autodesk` | app data: only with the app closed and a symlink back |
| 1.4 ГБ | 2.5 ГБ | 2.22× | можно переносить | `~/Downloads/ps4` | your files |
| 1.3 ГБ | 2.0 ГБ | 3.04× | можно переносить | `~/Desktop/kraken` | your files |
| 1.3 ГБ | 2.8 ГБ | 1.88× | можно переносить | `/Applications/Microsoft Word.app` | application |
| 1.2 ГБ | 5.1 ГБ | 1.31× | можно переносить | `~/Desktop/Pr` | your files |
| 1.2 ГБ | 5.6 ГБ | 1.27× | можно переносить | `~/Desktop/LA` | your files |
| 1.1 ГБ | 2.1 ГБ | 2.13× | с осторожностью | `~/Library/Application Support/Claude` | app data: only with the app closed and a symlink back |
| 1.1 ГБ | 2.1 ГБ | 2.08× | можно переносить | `/Applications/Microsoft PowerPoint.app` | application |
| 1.1 ГБ | 3.0 ГБ | 1.55× | кэши — лучше очистить | `~/.gradle` | cache: rebuilt on demand — clearing frees the full size |
| 1.1 ГБ | 1.4 ГБ | 3.92× | с осторожностью | `/Library/Developer/CommandLineTools` | app data: only with the app closed and a symlink back |
| 1.0 ГБ | 4.9 ГБ | 1.27× | нельзя | `~/Library/Group Containers/6N38VWS5BX.ru.keepcoder.Telegram` | sandboxed app data (macOS manages the path) |
| 1.0 ГБ | 7.2 ГБ | 1.17× | можно переносить | `~/Desktop/real3d` | your files |
| 1.0 ГБ | 4.3 ГБ | 1.30× | можно переносить | `~/Movies/CapCut` | your files |
| 1.0 ГБ | 4.4 ГБ | 1.29× | с осторожностью | `~/.android` | hidden tool data |
| 0.9 ГБ | 1.5 ГБ | 2.77× | можно переносить | `/Applications/Visual Studio Code.app` | application |
| 0.9 ГБ | 1.4 ГБ | 2.56× | можно переносить | `/Applications/ChatGPT.app` | application |
| 0.8 ГБ | 1.5 ГБ | 2.16× | с осторожностью | `/Applications/CapCut.app` | App Store app: updates expect it in /Applications |
| 0.8 ГБ | 1.2 ГБ | 2.74× | можно переносить | `/Applications/LM Studio.app` | application |
| 0.8 ГБ | 1.3 ГБ | 2.53× | можно переносить | `/Applications/Visual Studio.app` | application |
| 0.7 ГБ | 1.5 ГБ | 1.99× | с осторожностью | `/Applications/Google Chrome.app` | installs a system extension / privileged helper: re-approve or reinstall after moving |
| 0.7 ГБ | 3.7 ГБ | 1.24× | можно переносить | `~/Library/Unity/cache` | your files |
| 0.7 ГБ | 2.6 ГБ | 1.35× | можно переносить | `~/Movies/Desktop` | your files |
| 0.7 ГБ | 1.0 ГБ | 2.78× | можно переносить | `/Applications/CrossOver.app` | application |
| 0.6 ГБ | 2.9 ГБ | 1.26× | с осторожностью | `~/Library/Application Support/minecraft` | app data: only with the app closed and a symlink back |
| 0.6 ГБ | 0.8 ГБ | 4.70× | с осторожностью | `~/Library/Application Support/sirius-pool-tracker` | app data: only with the app closed and a symlink back |
| 0.6 ГБ | 1.0 ГБ | 2.33× | с осторожностью | `~/Library/Application Support/Zed` | app data: only with the app closed and a symlink back |
| 0.6 ГБ | 1.0 ГБ | 2.45× | с осторожностью | `/usr/local/share` | toolchain / package manager: paths are hard-coded |
| 0.6 ГБ | 0.8 ГБ | 2.99× | можно переносить | `/Applications/Blender.app` | application |
| 0.6 ГБ | 3.1 ГБ | 1.22× | с осторожностью | `~/Library/Application Support/Lumen` | app data: only with the app closed and a symlink back |
| 0.5 ГБ | 3.3 ГБ | 1.20× | с осторожностью | `~/Library/Application Support/MacWhisper` | app data: only with the app closed and a symlink back |
| 0.5 ГБ | 0.7 ГБ | 4.34× | можно переносить | `~/java_error_in_studio.hprof` | your files |
| 0.5 ГБ | 0.9 ГБ | 2.30× | можно переносить | `/Applications/Claude.app` | application |
| 0.5 ГБ | 0.7 ГБ | 4.27× | с осторожностью | `~/Library/Application Support/pyinstaller` | app data: only with the app closed and a symlink back |
| 0.5 ГБ | 0.8 ГБ | 2.66× | можно переносить | `/Applications/pgAdmin 4.app` | application |
| 0.5 ГБ | 2.6 ГБ | 1.22× | кэши — лучше очистить | `~/Library/Caches/Real3D` | cache: rebuilt on demand — clearing frees the full size |
| 0.5 ГБ | 0.7 ГБ | 2.79× | можно переносить | `/Applications/MetashapePro.app` | application |
| 0.5 ГБ | 0.9 ГБ | 2.10× | с осторожностью | `~/.antigravity` | hidden tool data |
| 0.5 ГБ | 0.8 ГБ | 2.38× | с осторожностью | `~/Library/Developer/CoreSimulator` | app data: only with the app closed and a symlink back |
| 0.5 ГБ | 0.7 ГБ | 2.74× | можно переносить | `/Applications/4K Video Downloader+.app` | application |
| 0.5 ГБ | 2.8 ГБ | 1.19× | с осторожностью | `/Library/Application Support/Logic` | app data: only with the app closed and a symlink back |
| 0.4 ГБ | 1.6 ГБ | 1.38× | можно переносить | `~/decaf-emu` | your files |
| 0.4 ГБ | 0.9 ГБ | 1.93× | можно переносить | `/Applications/Arc.app` | application |
| 0.4 ГБ | 0.7 ГБ | 2.67× | можно переносить | `/Applications/Wine Stable.app` | application |
| 0.4 ГБ | 0.6 ГБ | 2.60× | можно переносить | `/Applications/Gemini.app` | application |
| 0.4 ГБ | 0.4 ГБ | 12.95× | можно переносить | `~/Documents/Dolphin Emulator` | your files |
| 0.3 ГБ | 0.5 ГБ | 2.98× | можно переносить | `/Applications/AyuGram.app` | application |
| 0.3 ГБ | 0.5 ГБ | 2.73× | можно переносить | `/Applications/Arduino IDE.app` | application |
| 0.3 ГБ | 0.5 ГБ | 2.69× | можно переносить | `/Applications/Arduino.app` | application |
| 0.3 ГБ | 2.0 ГБ | 1.19× | с осторожностью | `~/.local` | hidden tool data |
| 0.3 ГБ | 0.5 ГБ | 2.43× | можно переносить | `/Applications/Unity Hub.app` | application |
| 0.3 ГБ | 0.5 ГБ | 2.71× | можно переносить | `/Applications/UltiMaker Cura.app` | application |
| 0.3 ГБ | 0.5 ГБ | 2.47× | можно переносить | `/Applications/SaluteSpeech App.app` | application |
| 0.3 ГБ | 0.5 ГБ | 2.66× | с осторожностью | `/Applications/Pages.app` | App Store app: updates expect it in /Applications |
| 0.3 ГБ | 1.4 ГБ | 1.26× | можно переносить | `~/Desktop/МА` | your files |
| 0.3 ГБ | 1.8 ГБ | 1.19× | кэши — лучше очистить | `~/Library/Caches/Google` | cache: rebuilt on demand — clearing frees the full size |
| 0.3 ГБ | 0.5 ГБ | 2.73× | можно переносить | `/Applications/Antigravity.app` | application |
| 0.3 ГБ | 0.6 ГБ | 1.88× | с осторожностью | `~/.claude` | hidden tool data |
| 0.3 ГБ | 0.4 ГБ | 2.76× | можно переносить | `/Applications/Utilities` | application folder (move the whole folder; KiCad/Unity/Autodesk already run from the disk) |
| 0.3 ГБ | 0.6 ГБ | 2.00× | с осторожностью | `/Applications/Keynote.app` | App Store app: updates expect it in /Applications |
| 0.3 ГБ | 0.4 ГБ | 3.29× | можно переносить | `/Applications/Zed.app` | application |
| 0.3 ГБ | 0.7 ГБ | 1.72× | с осторожностью | `~/Library/Application Support/Antigravity` | app data: only with the app closed and a symlink back |
| 0.3 ГБ | 0.5 ГБ | 2.54× | с осторожностью | `~/.wine-openbr` | hidden tool data |
| 0.3 ГБ | 0.4 ГБ | 2.99× | с осторожностью | `/Library/Application Support/Logitech.localized` | app data: only with the app closed and a symlink back |
| 0.3 ГБ | 0.5 ГБ | 2.25× | можно переносить | `/Applications/Obsidian.app` | application |
| 0.3 ГБ | 0.5 ГБ | 2.24× | можно переносить | `/Applications/Tor Browser.app` | application |
| 0.3 ГБ | 0.6 ГБ | 1.83× | с осторожностью | `~/Library/Application Support/4kdownload.com` | app data: only with the app closed and a symlink back |
| 0.3 ГБ | 0.5 ГБ | 2.30× | можно переносить | `/Applications/Logicly.app` | application |
| 0.3 ГБ | 0.5 ГБ | 2.23× | можно переносить | `/Applications/logioptionsplus.app` | application |
| 0.3 ГБ | 0.5 ГБ | 2.36× | с осторожностью | `/Applications/OBS.app` | installs a system extension / privileged helper: re-approve or reinstall after moving |
| 0.3 ГБ | 0.4 ГБ | 2.42× | нельзя | `~/Library/Containers/com.microsoft.teams2` | sandboxed app data (macOS manages the path) |
| 0.3 ГБ | 0.4 ГБ | 2.74× | с осторожностью | `/Applications/zoom.us.app` | installs a system extension / privileged helper: re-approve or reinstall after moving |
| 0.3 ГБ | 0.4 ГБ | 2.39× | с осторожностью | `/Applications/Numbers.app` | App Store app: updates expect it in /Applications |
| 0.2 ГБ | 0.4 ГБ | 2.59× | можно переносить | `/Applications/balenaEtcher.app` | application |
| 0.2 ГБ | 0.4 ГБ | 2.88× | можно переносить | `/Applications/OpenMTP.app` | application |
| 0.2 ГБ | 0.6 ГБ | 1.67× | можно переносить | `~/Documents/Вся почта, включая _Спам_ и _Корзину_.mbox` | your files |
| 0.2 ГБ | 0.4 ГБ | 2.59× | можно переносить | `/Applications/Factory Bridge.app` | application |
| 0.2 ГБ | 0.4 ГБ | 2.07× | можно переносить | `/Applications/Yandex.app` | application |
| 0.2 ГБ | 0.5 ГБ | 2.04× | с осторожностью | `/opt/devkitpro` | toolchain / package manager: paths are hard-coded |
| 0.2 ГБ | 3.4 ГБ | 1.07× | можно переносить | `~/Movies/Captures` | your files |
| 0.2 ГБ | 0.7 ГБ | 1.48× | можно переносить | `/Applications/WeDo 2.0.app` | application |
| 0.2 ГБ | 0.3 ГБ | 3.02× | с осторожностью | `~/Library/Application Support/com.openai.atlas` | app data: only with the app closed and a symlink back |
| 0.2 ГБ | 0.7 ГБ | 1.49× | с осторожностью | `~/Library/Application Support/Yandex` | app data: only with the app closed and a symlink back |
| 0.2 ГБ | 0.3 ГБ | 3.15× | с осторожностью | `~/.wine` | hidden tool data |
| 0.2 ГБ | 0.4 ГБ | 2.00× | кэши — лучше очистить | `~/Library/Caches/UnityHub` | cache: rebuilt on demand — clearing frees the full size |
| 0.2 ГБ | 0.3 ГБ | 2.61× | нельзя | `~/Library/Group Containers/UBF8T346G9.Office` | sandboxed app data (macOS manages the path) |
| 0.2 ГБ | 0.4 ГБ | 1.99× | кэши — лучше очистить | `~/Library/Caches/unityhub-updater` | cache: rebuilt on demand — clearing frees the full size |
| 0.2 ГБ | 1.0 ГБ | 1.25× | с осторожностью | `~/Library/Application Support/YandexMusic` | app data: only with the app closed and a symlink back |
| 0.2 ГБ | 0.3 ГБ | 2.76× | можно переносить | `/Applications/Участники смены.app` | application |
| 0.2 ГБ | 0.6 ГБ | 1.45× | можно переносить | `/Applications/Processing.app` | application |
| 0.2 ГБ | 0.3 ГБ | 2.48× | кэши — лучше очистить | `~/Library/Caches/ru.yandex.desktop.music.ShipIt` | cache: rebuilt on demand — clearing frees the full size |
| 0.2 ГБ | 0.3 ГБ | 1.99× | кэши — лучше очистить | `~/Library/Caches/antigravity-updater` | cache: rebuilt on demand — clearing frees the full size |
| 0.0 ГБ | 2.4 ГБ | 1.01× | кэши — лучше очистить | `~/Library/Caches/Homebrew` | cache: rebuilt on demand — clearing frees the full size |
| 0.0 ГБ | 0.9 ГБ | 1.01× | кэши — лучше очистить | `~/Library/Caches/pip` | cache: rebuilt on demand — clearing frees the full size |
| 0.0 ГБ | 0.4 ГБ | 1.00× | кэши — лучше очистить | `~/Library/Caches/sideloadly` | cache: rebuilt on demand — clearing frees the full size |
