# Zapret Manager RS (Rust)

Менеджер стратегий zapret для Windows: **один exe (~8 МБ)**, без Python. Использует уже установленную папку zapret (`winws.exe` / `winws2.exe`, `general*.bat`, `lists`, `lua`, `utils`); BCU, Discord, yt-dlp, ffmpeg, whisper.cpp и модели скачиваются только по кнопке. Текущая версия — **0.3.1**.

## Установка

- **Установщик**: `ZapretManagerRS-Setup-0.2.0.exe` (Inno Setup). Ставит программу в `%LOCALAPPDATA%\ZapretManagerRS` без прав администратора, создаёт ярлык в меню «Пуск» и **ярлык на рабочем столе** (галочка «Создать ярлык на рабочем столе» отмечена по умолчанию), добавляет деинсталлятор. Если менеджер уже запущен, установщик закроет его перед заменой файлов.
- **Портативно**: просто запустить `ZapretManagerRS.exe` (при наличии `portable.flag` рядом с exe настройки хранятся рядом, иначе в `%LOCALAPPDATA%\ZapretManagerRS`).
- При запуске нужны права администратора (WinDivert) — программа сама показывает UAC-запрос. Не запускайте одновременно с Python-версией Zapret Manager: Rust-версия предупредит баннером и предложит закрыть её.

## Что умеет

### Обход и стратегии
- Автопоиск папки zapret (`ZAPRET_ROOT`, сохранённый путь, рядом с exe, Рабочий стол, Загрузки, Документы, OneDrive\Desktop).
- Разбор `general*.bat` без запуска батников: раскрытие `%BIN%`, `%LISTS%`, `%GameFilterTCP/UDP%`, `%YoutubeWSOptions%`, `%YoutubeWSProfile%` и т.д.; аргументы — через Windows `CommandLineToArgvW` (как CRT). Проверено на 24 стратегиях zapret: командные строки совпадают с Python-версией 1:1.
- YouTube WS (`auto` → `ws-disorder` как в `service.bat`, `ws-disorder`, `ws-disorder2`, `ws-fake`, `disabled`).
- Запуск/остановка `winws2.exe` (или `winws.exe` из стратегии) без окна консоли, лог winws в `logs\winws-*.log`, Job Object с `KILL_ON_JOB_CLOSE`, остановка конфликтующей службы `zapret`.
- Пробы: Discord (API, Gateway, CDN), YouTube (сайт, картинки, TLS-рукопожатие до CDN googlevideo, скачивание 300 КБ видео без yt-dlp через Innertube-клиент ANDROID_VR), Telegram/WhatsApp/Instagram, `utils\targets.txt` (HTTP и `PING:`). Повтор неудачных проб, рейтинг стратегий.
- Быстрый и полный подбор, лучшая частичная стратегия, watchdog (каждая 5-я проверка полная с видео), пауза 60 с между переключениями, защита при отсутствии интернета.

### Пункт 1: ежедневное использование
- **Трей**: закрытие окна крестиком сворачивает в трей (обход продолжает работать); меню трея — «Открыть Zapret Manager RS» / «Выход (остановить обход)»; клик по иконке открывает окно; тултип показывает статус.
- **Автозапуск** (Настройки): задача Планировщика `ZapretManagerRS` с наивысшими правами (ONLOGON, задержка 15 с) — запуск без UAC. При старте задача пересоздаётся, если exe переехал.
- **Защита от Python-менеджера**: если запущен `ZapretManager.exe`, старт блокируется, в окне появляется баннер «Закрыть Python-менеджер»; после его закрытия (кнопкой или вручную в трее) обход запускается автоматически.
- **Force TCP** (Настройки): `QuicAllowed=0` в HKLM для установленных Chrome/Edge/Brave/Vivaldi/Opera/Yandex, для Firefox — правило брандмауэра UDP 443; при выключении и при выходе из программы всё снимается.

### Пункт 2: замена Python-версии
- **«Мои адреса»** (кнопка в панели инструментов): свои сайты → `list-general-user.txt`, исключения → `list-exclude-user.txt`, YouTube/Discord исключить нельзя; **RuTracker** — добавление/удаление `rutracker.net`, `rutracker.org` в `list-general-user.txt`. Маркеры и формат файлов совпадают с Python-версией (проверено сравнением с `core/service_lists.py`: 14 файлов идентичны).
- Служебные списки: домены Telegram/WhatsApp/Instagram и исключения Microsoft/Minecraft, очистка list-exclude-user.txt от YouTube/Discord, добавление обязательных доменов YouTube/Discord в основные списки, предупреждения о заглушке IPSet. Изменения списков применяются к следующему запуску winws («Подобрать стратегию», «Переподключить» или перезапуск).
- **Журнал**: переключатель DEBUG в панели журнала, уровень записи в файл (DEBUG/INFO/WARN/ERROR), хранение N дней + не больше 100 файлов winws-логов.
- **Диагностика**: кнопка «Диагностика» собирает zip в `exports\` (логи, `config-redacted.json`, `selftest.txt` с полными пробами, `system.txt`, `strategies.txt`) и открывает папку.
- **Обновления zapret** (GitHub Flowseal/zapret-discord-youtube): кнопка «Проверить обновления», при `auto_update` — автопроверка раз в сутки при старте; установка с бэкапом в `backup\`, сохранением пользовательских списков, полным бенчмарком и автооткатом, если новая версия не дала рабочих стратегий. В окне «Обновления» — список резервных копий с кнопкой «Откатить».
- **Самообновление менеджера**: GitHub Releases репозитория `mazitov5atbip-source/zapret-manager-rs` (ассет `ZapretManagerRS.exe`): проверка версии, скачивание с проверкой SHA-256, замена exe скрытым PowerShell-скриптом после выхода и перезапуск.

### BCU и Discord
- **Discord**: «Открыть Discord» (через `Update.exe --processStart Discord.exe`), если не установлен — «Установить Discord» (официальный установщик с discord.com, тихая установка).
- **BCU (Bulk Crap Uninstaller)**: установка портативной сборки с GitHub в `%LOCALAPPDATA%\ZapretManagerRS\tools\BCUninstaller` (скачивание с прогрессом/отменой, проверка SHA-256, запуск, «Обновить», «Удалить»). Используется проверенный `BCUninstaller_6.2.0_portable.zip`: новый 6.3 публикуется только как `.7z` (100 МБ), а 7z-кодеки не поддерживаются встроенным распаковщиком.

### Переводчик YouTube + встроенный плеер (0.3.x)
- Кнопка **«Переводчик YouTube»** в панели инструментов (или запуск с аргументом `--translator`): вставляете ссылку → «Перевести». Ссылку можно вставлять в любом виде: `youtube.com/watch?v=…`, `youtu.be/…` (без `https://` тоже), `m.youtube.com`, `music.youtube.com` или текст с ссылкой внутри. Конвейер: `yt-dlp.exe` (видео ≤720p, предпочтительно H.264/MP4) → `ffmpeg.exe` → `whisper.cpp` (`whisper-cli.exe`, CPU BLAS; модели `turbo` 547 МБ для качества или `small` 465 МБ для скорости) → перевод на русский (Google Translate `translate.googleapis.com`, запасные `clients5.google.com` и MyMemory) → нейроголос **edge-tts** (`ru-RU-DmitryNeural` / `ru-RU-SvetlanaNeural`, свой WebSocket-клиент на `tungstenite + native-tls`, без Python) → сборка ffmpeg. Если `speech.platform.bing.com` недоступен (провайдер режет TLS до серверов Microsoft — в РФ бывает), переводчик один раз пишет предупреждение в журнал и дальше озвучивает **резервным голосом Google Translate TTS** (`translate.googleapis.com/translate_tts`, текст режется на куски ≤160 символов и склеивается в MP3), чтобы перевод всё равно получился.
- Результат в `%LOCALAPPDATA%\ZapretManagerRS\translations\<дата-время>\`: `video.mp4` с **двумя аудиодорожками** («Оригинал» + «Русский перевод»: нейроголос поверх тихого оригинала, `language=rus`), субтитры `video.ru.srt` и `video.orig.srt`, опционально `video.dub.mp4` (русская дорожка вместо оригинала, галочка «Файл-дубляж»). Если видео уже на русском — перевод и озвучка пропускаются, сохраняется исходник и субтитры.
- Подгонка озвучки под тайминг: каждая фраза синтезируется в своём окне; при нехватке времени сначала ускоряется сам голос (параметр `rate` edge-tts), затем `atempo` (до 1.6×), дорожка собирается по таймлайну и сводится с приглушённым оригиналом. У резервного Google TTS параметра скорости нет — для него сразу используется `atempo`.
- **Встроенный плеер** (в том же окне): кадры декодирует ffmpeg в RGBA-поток и egui рисует их текстурой, звук выводится через cpal (WASAPI); есть пауза/воспроизведение, перемотка слайдером и ±10 с, переключение дорожек «Оригинал»/«Русский», субтитры поверх видео (русские для русской дорожки, оригинальные для оригинала). Последний переведённый ролик открывается в плеере и после перезапуска приложения.
- Прогресс по этапам, отмена («Отменить перевод» или «Отменить операцию» в сайдбаре), журнал этапов. При первом переводе автоматически скачиваются `yt-dlp.exe` (22 МБ), `ffmpeg/ffprobe` (114 МБ), `whisper.cpp` (21 МБ) и выбранная модель (465/547 МБ) в `tools\` с прогрессом и отменой. Модели Whisper (официальные файлы ggml-org/whisper.cpp, MIT) сначала берутся из GitHub-релиза `models-v1` этого репозитория, затем с `huggingface.co` и `hf-mirror.com` — так скачивание работает, даже когда HuggingFace заблокирован.
- Неполные папки переводов после ошибки/отмены удаляются; при ошибке в журнале видны этап и причина (включая имя недоступной пробы для диагностики обхода).
- Ограничения: перевод только на русский; Google Translate, edge-tts и Google TTS — неофициальные бесплатные сервисы (возможны 429/блокировки, предусмотрены повторы и запасные endpoint'ы); резервный голос Google TTS — женский и без управления темпом (качество и интонация проще, чем у нейроголосов Edge); для скачивания с YouTube нужен активный обход zapret; скорость Whisper на Ryzen 5 3600 (CPU): ~15 с на 19-секундный ролик (turbo) и ~5 с (small).

### Импорт из Python-версии
- При первом запуске или если в config.json не хватает полей (старая сборка Rust), из `%LOCALAPPDATA%\ZapretManager\config.json` подтягиваются настройки (включая свои адреса, исключения, RuTracker, Force TCP, auto_update), рейтинги и последняя стратегия.

## Чего пока нет
- YouTube через WARP/usque, прокси Telegram, редактирование `targets.txt`, Windows-всплывашки (уведомления — баннер в окне и тултип трея).
- У переводчика: только русский язык перевода; перевод и озвучка требуют интернет (полностью офлайн-синтез не подключён: при недоступности edge-tts используется Google Translate TTS); выбор разрешения/формата видео не настраивается (≤720p MP4).
- BCU ставится версии 6.2 (не 6.3 — см. выше).

## Запуск

```
ZapretManagerRS.exe
```

Данные: `%LOCALAPPDATA%\ZapretManagerRS\` (`config.json`, `logs\`, `backup\`, `exports\`, `tools\`, `updates\`) или рядом с exe при `portable.flag`.

### CLI (без GUI)

```
ZapretManagerRS.exe --version
--list / --dump-json                 стратегии general*.bat
--probe [quick]                      сетевые пробы (без запуска winws)
--check-updates                      обновления zapret и менеджера с GitHub
--apply-lists                        применить свои адреса/исключения/rutracker из config.json
--diag [path.zip]                    диагностический архив
--bcu-check / --bcu-install / --bcu-remove / --bcu-info
--discord-info
--autostart-status / --autostart-on / --autostart-off
--translate <url> [turbo|small] [male|female] [dub]   перевод видео из консоли (без GUI)
--tts-test <out.mp3> [ru-RU-Voice] <текст>            проверка edge-tts
--player-test <video.mp4> [секунды]                   проверка декодера/звука плеера (без окна)
ZapretManagerRS.exe --translator                      запустить GUI сразу с окном переводчика
```

## Сборка

Нужны Rust `x86_64-pc-windows-gnu` и инструменты MinGW-w64 (`gcc/ld/as/dlltool`; на этом ПК — `%LOCALAPPDATA%\zm-tools\mingw64\bin`).

```powershell
.\build.ps1
```

Скрипт подставляет `PATH`, задаёт `CARGO_TARGET_DIR` в ASCII-путь (`%LOCALAPPDATA%\ZapretManagerRS-build`; GNU `ld` не понимает кириллицу в пути), встраивает в exe иконку и версию (`build.rs`, `windres`) и кладёт `ZapretManagerRS.exe` в `dist\`. Перед пересборкой запущенный exe нужно закрыть (трей → Выход); если он всё же запущен, новая сборка сохраняется как `dist\ZapretManagerRS.new.exe`.

Установщик (нужен Inno Setup 6, `ISCC.exe`):

```powershell
.\build-installer.ps1
# или: ISCC.exe /DMyAppVersion=0.2.0 installer.iss
```

Результат — `dist\ZapretManagerRS-Setup-<версия>.exe`. Версия берётся из `Cargo.toml`.

Зависимости: `eframe`/`egui` 0.38 (glow), `tray-icon` 0.28, `ureq` 2.12 + `native-tls` (Schannel), `cpal` 0.18 (WASAPI), `tungstenite` 0.30 + `native-tls` (edge-tts), `zip` 0.6, `winreg`, `sha2`, `idna`, `uuid`, `regex`, `chrono`, `serde`, `windows-sys` 0.59. Exe статический (`crt-static`), DLL рядом не нужны.
