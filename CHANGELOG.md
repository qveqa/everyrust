# Changelog

## 0.3.6

### Русский

- В GUI исправлено вертикальное выравнивание текста и мигающего курсора в строке поиска (`Align2::LEFT_CENTER`, симметричные отступы).
- Установщик `everyrust-installer` переведён на английский язык и оформлен в классическом угловатом бело-синем стиле (`CornerRadius::ZERO`, острые углы окна на Windows 11, плавный hover/press-эффект у кнопок).
- Обновлены `README.md`, `README.en.md` и скриншот главного окна `assets/everyrust-window.png`.

### English

- In the GUI, vertically centered text and the blinking caret inside the search box (`Align2::LEFT_CENTER` with symmetric padding).
- Rewrote `everyrust-installer` in English with a classic sharp-cornered white-and-blue style (`CornerRadius::ZERO`, sharp Windows 11 window corners, and smooth animated button hover/press feedback).
- Updated `README.md`, `README.en.md`, and the main window screenshot `assets/everyrust-window.png`.

## 0.3.5

### Русский

- В GUI добавлено множественное выделение элементов перетягиванием мыши (рамкой) с проверкой пересечения области колонок и автопрокруткой у краёв списка.
- Поддержаны `Ctrl+клик`, `Shift+клик`, `Ctrl+перетягивание`, `Shift+стрелки` / `Shift+PageUp/PageDown`, `Ctrl+A` (вне поля поиска), построчное копирование всех выделенных путей (`Ctrl+C` / контекстное меню), удаление выбранных файлов в Корзину (`Delete`) и отображение количества и суммарного размера в статус-баре.

### English

- Added multi-item rubber-band (marquee) drag selection in the GUI with column-bounds hit testing and edge auto-scrolling.
- Added `Ctrl+click`, `Shift+click`, `Ctrl+drag`, `Shift+Arrow` / `Shift+PageUp/PageDown`, `Ctrl+A` (outside the search box), multi-path clipboard copy (`Ctrl+C` / context menu), batch Recycle Bin deletion (`Delete`), and selected count + total size summary in the status bar.

## 0.3.4

### Русский

- Существенно снижено потребление памяти без потери скорости:
  - Из `SearchIndex` удалён дублирующий буфер имён в нижнем регистре (`lower`, `lower_at`, `lower_len`); регистронезависимый поиск работает напрямую по `nodes.names` через `memchr`/`memchr2` + `eq_ignore_ascii_case` с флагом `NON_ASCII` и переиспользуемым буфером для не-ASCII имён.
  - В GUI отключено хранение неиспользуемых `created` и `attributes` (`strip_extra_meta`), вызывается `Nodes::shrink_to_fit()`, а списки `hits` и `result_order` переведены на `u32` без дублирования при пустой строке поиска.
  - Чтение и запись кэша (`cache::load`, `cache::save_index`) переведены на потоковый режим через 64 КиБ буфер без выделения полного файла в памяти.
  - В GUI убран `mimalloc` для мгновенного возврата крупных буферов ОС и отключены встроенные `default_fonts` `eframe` в пользу системного `segoeui.ttf`.

### English

- Substantially reduced memory usage without sacrificing search speed:
  - Removed the duplicate lowercase name store (`lower`, `lower_at`, `lower_len`) from `SearchIndex`; case-insensitive search now scans `nodes.names` directly via `memchr`/`memchr2` + `eq_ignore_ascii_case`, using a `NON_ASCII` flag and reusable scratch buffer for non-ASCII names.
  - Dropped unused `created` and `attributes` arrays in the GUI (`strip_extra_meta`), called `Nodes::shrink_to_fit()`, and switched GUI `hits` and `result_order` to `u32` without cloning `result_order` on empty queries.
  - Switched index cache load/save (`cache::load`, `cache::save_index`) to 64 KiB streaming I/O, avoiding full-file buffers in RAM.
  - Removed `mimalloc` in the GUI so large freed buffers return immediately to Windows, and disabled `eframe` `default_fonts` in favor of system `segoeui.ttf`.

## 0.3.3

### Русский

- В GUI исправлено выделение строки при нажатии ЛКМ: фон выделения и пунктирная рамка теперь начинаются после иконки, не затрагивая её; текст в строках и заголовках колонок выровнен по визуальному центру глифов.
- Обновлён интерфейс установщика `everyrust-installer`: аккуратные карточки, подзаголовки шагов, индикатор прогресса и современные кнопки.

### English

- In the GUI, fixed row selection highlight and focus outline to start after the icon so the icon itself is never highlighted, and vertically centered row and header text by glyph visual bounds.
- Polished the `everyrust-installer` wizard UI with clean cards, step subtitles, progress bar, and modern buttons.

## 0.3.2

### Русский

- В GUI убрано затемнение иконки при выделении строки, выровнен по центру заголовок активной колонки и отключено затенение по краям `ScrollArea`.
- Установщик `everyrust-installer` переработан в пошаговый мастер: выбор папки установки (`C:\Program Files\EveryRust` по умолчанию), выбор хранения настроек, опции автозапуска при старте Windows, ярлыка в меню «Пуск» (`C:\ProgramData\Microsoft\Windows\Start Menu\Programs\EveryRust.lnk`) и ярлыка на рабочем столе (`EveryRust.lnk`), а также `uninstall.exe` и регистрация в «Установке и удалении программ».

### English

- In the GUI, removed icon dimming on row selection, centered the active column header label, and disabled `ScrollArea` edge fade gradients.
- Rewrote `everyrust-installer` as a wizard GUI installer and uninstaller: install location selection (`C:\Program Files\EveryRust` by default), data storage option, startup launch toggle, Start Menu (`C:\ProgramData\Microsoft\Windows\Start Menu\Programs\EveryRust.lnk`) and Desktop (`EveryRust.lnk`) shortcuts, plus `uninstall.exe` and Windows Apps & Features registration.

## 0.3.1

### Русский

- Добавлен установщик `everyrust-installer`: устанавливает `everyrust-gui.exe` в `C:\Program Files\EveryRust\everyrust-gui.exe` и создаёт ярлык `EveryRust.lnk` в `C:\ProgramData\Microsoft\Windows\Start Menu\Programs`.

### English

- Added Windows installer `everyrust-installer`: installs `everyrust-gui.exe` to `C:\Program Files\EveryRust\everyrust-gui.exe` and creates a Start Menu shortcut at `C:\ProgramData\Microsoft\Windows\Start Menu\Programs\EveryRust.lnk`.

## 0.3.0

### Русский

- Ускорен поиск по маскам и путям: для простых ASCII-масок (`*.ext`, `prefix*`, `prefix*suffix`, `*sub*`) используется быстрый путь без регулярных выражений, а при поиске по пути (`Match Path`) строится только нужный регистр пути за один проход предков.
- Ускорена сортировка результатов: ключ сортировки сжат с 32 до 16 байт, для сортировки по имени добавлена многопроходная обработка общих 8-байтных префиксов.
- Оптимизировано построение индекса и обход каталогов: при сканировании папки в индекс дерево строится напрямую без промежуточных `PathBuf` для каждого файла, группировка по родителям переведена на линейный проход, добавлен быстрый внутренний хэшер для таблиц поиска.
- Ускорено чтение и запись списков `.efu`/`.csv`, слияние записей журнала USN, разбор дат ISO 8601 и потоковый экспорт результатов в GUI без промежуточной сборки большой строки в памяти.
- Исправлена проверка некорректных дат и смещений ISO 8601, очистка отслеживаемых удалённых файлов в GUI при ошибке чтения, удалён мёртвый код и устранены предупреждения `clippy`.
- Отключено системное скругление углов окна на Windows 11 (`DWMWA_WINDOW_CORNER_PREFERENCE = DWMWCP_DONOTROUND`) для сохранения острых границ, как в оригинале.

### English

- Faster wildcard and path matching: simple ASCII globs (`*.ext`, `prefix*`, `prefix*suffix`, `*sub*`) take a fast path without invoking the regex engine, and `-match-path` builds only the required path case in a single ancestor chain traversal.
- Faster result sorting: sort keys were shrunk from 32 to 16 bytes, and sorting by name uses multi-pass 8-byte prefix sorting on tied runs.
- Faster index construction and directory scanning: `scan_index` builds `Nodes` directly without per-file `PathBuf` allocations, parent grouping uses linear-time bucket counting, and internal lookup maps use a fast non-cryptographic hasher.
- Faster `.efu`/`.csv` reading and writing, USN record collapsing, ISO 8601 parsing, and streaming GUI result export via `BufWriter` without allocating a giant string.
- Fixed validation of malformed ISO 8601 times and timezone offsets, cleanup of `deleted_files` in the GUI on read errors, removed dead code, and resolved all `clippy` warnings.
- Disabled Windows 11 rounded window corners (`DWMWA_WINDOW_CORNER_PREFERENCE = DWMWCP_DONOTROUND`) to keep sharp window edges.

## 0.2.8

### Русский

- Индекс хранится как дерево имён, как в Everything: вместо полного пути у каждой записи есть имя, ссылка на папку и метаданные в общих массивах. На 878 тыс. файлов индекс занимает около 90 МБ вместо 470 МБ.
- MFT сразу строит дерево, без промежуточных полных путей.
- Журнал изменений NTFS (USN): после первого чтения MFT приложение сохраняет позицию в журнале. При следующем запуске оно применяет только изменения с прошлого раза, без повторного чтения MFT. Во время работы изменения тоже приходят из журнала, поэтому массовые изменения файлов больше не вызывают полного пересканирования.
- Индекс сохраняется и при закрытии окна. Формат файла индекса изменился; старый файл будет создан заново.
- Из строки состояния убраны время индексации, способ и подсказка с подробностями.

### English

- The index is a tree of names, as in Everything: instead of a full path, each entry has a name, a link to its folder, and metadata in shared arrays. For 878,000 files the index takes about 90 MB instead of 470 MB.
- The MFT reader builds the tree directly, without full paths in between.
- NTFS change journal (USN): after the first MFT read, the app saves its position in the journal. On the next start, it applies only the changes since the last run, without reading the MFT again. While the app runs, changes also come from the journal, so mass file changes no longer cause a full rescan.
- The index is also saved when the window closes. The index file format changed; the old file is created again.
- The status bar no longer shows the indexing time, the method, or the tooltip with details.

## 0.2.7

### Русский

- После сканирования индекс сохраняется в `%LOCALAPPDATA%\EveryRust`. При следующем запуске окно показывает сохранённый индекс сразу (1,5 млн записей загружаются примерно за 0,1 с), а свежий индекс заменяет его в фоне. `EVERYRUST_NO_CACHE` отключает сохранение.
- Строка состояния показывает способ индексации и время, например `indexed in 0.42 s (MFT)`. Если MFT прочитать не удалось, подсказка показывает причину.
- Чтение MFT пропускает блоки без используемых записей по битовой карте `$MFT`.
- На жёстком диске MFT читается одним потоком по порядку, на SSD — четырьмя потоками. Тип диска определяется через `IOCTL_STORAGE_QUERY_PROPERTY`. На NVMe четыре потока оказались быстрее всего, а 16 потоков (0.2.6 открывал том заново на каждый блок) — медленнее одного.
- Том читается мимо кэша Windows (`FILE_FLAG_NO_BUFFERING`) в буферы, выровненные по 4 КиБ. Том открывается один раз на поток чтения, а не на каждый блок.
- Подсказка над строкой состояния показывает, на что ушло время чтения MFT: размер, открытие, чтение со скоростью и построение путей. `EVERYRUST_DEBUG_SCAN` выводит то же в консоль.
- Настройки чтения MFT для замеров: `EVERYRUST_MFT_READERS`, `EVERYRUST_MFT_BLOCK_KIB`, `EVERYRUST_MFT_BUFFERED`.

### English

- After a scan, the index is saved to `%LOCALAPPDATA%\EveryRust`. On the next start, the window shows the saved index at once (1.5 million entries load in about 0.1 s), and the fresh index replaces it in the background. `EVERYRUST_NO_CACHE` turns off saving.
- The status bar shows how the index was built and how long it took, for example `indexed in 0.42 s (MFT)`. When the MFT cannot be read, a tooltip shows why.
- MFT reading skips blocks without records in use, according to the `$MFT` bitmap.
- On a hard disk, the MFT is read by one thread in disk order; on an SSD, by four threads. The disk type comes from `IOCTL_STORAGE_QUERY_PROPERTY`. On an NVMe drive, four threads were fastest, and 16 threads were slower than one.
- The volume is read without the Windows file cache (`FILE_FLAG_NO_BUFFERING`) into buffers aligned to 4 KiB. Each reader thread opens the volume once instead of once per block (0.2.6 opened it again for every block).
- The status bar tooltip shows where the MFT read time went: size, open, read with throughput, and path building. `EVERYRUST_DEBUG_SCAN` prints the same to the console.
- MFT read settings for measurements: `EVERYRUST_MFT_READERS`, `EVERYRUST_MFT_BLOCK_KIB`, `EVERYRUST_MFT_BUFFERED`.

## 0.2.6

### Русский

- Корень диска NTFS (по умолчанию `C:\`) индексируется чтением главной таблицы файлов (MFT) напрямую с тома, как в Everything. Блоки MFT читаются и разбираются параллельно. Обход каталогов остаётся запасным вариантом без прав администратора и для дисков не NTFS. `EVERYRUST_NO_MFT` отключает чтение MFT.
- На образе NTFS со 141 тыс. записей чтение MFT заняло около 70 мс, а обход каталогов того же образа — от 4,5 до 7,3 с. Замер сделан в Wine, а не в Windows; на реальном диске время зависит от скорости чтения MFT.
- Обход каталогов использует `FindFirstFileExW` с `FIND_FIRST_EX_LARGE_FETCH`: больше записей за один системный вызов.
- Записи из MFT идут в порядке путей, поэтому сортировка по пути почти мгновенна, а другие сортировки сравнивают номера записей вместо путей. Сравнение путей работает с байтами. На 1,5 млн записей начальная сортировка по размеру ускорилась с 411 до 37 мс, построение порядка путей — с 1070 до 4 мс.
- Распределитель памяти mimalloc ускоряет построение индекса и освобождение памяти. Старый индекс после `F5` освобождается в фоновом потоке, поэтому окно не замирает.

### English

- An NTFS drive root (`C:\` by default) is indexed by reading the Master File Table (MFT) directly from the volume, as Everything does. MFT blocks are read and parsed in parallel. The directory walk stays as the fallback without administrator privileges and for drives that are not NTFS. `EVERYRUST_NO_MFT` turns off MFT reading.
- On an NTFS image with 141,000 entries, reading the MFT took about 70 ms, and walking the directories of the same image took 4.5 to 7.3 s. This was measured in Wine, not Windows; on a real drive the time depends on how fast the MFT can be read.
- The directory walk uses `FindFirstFileExW` with `FIND_FIRST_EX_LARGE_FETCH`, which returns more entries per system call.
- MFT entries arrive in path order, so sorting by path is almost instant and other sorts compare entry numbers instead of paths. Path comparison works on bytes. With 1.5 million entries, the initial size sort dropped from 411 ms to 37 ms, and building the path order from 1,070 ms to 4 ms.
- The mimalloc allocator speeds up index building and freeing memory. After `F5`, the old index is freed on a background thread, so the window does not freeze.

## 0.2.5

### Русский

- Двойной клик и `Enter` открывают файл через Windows Shell, а не через `cmd`. Раньше имя файла с `&`, например `invoice&calc.exe`, могло запустить другую команду, в том числе с правами администратора.
- По умолчанию приложение индексирует только диск `C:\`. Другие диски можно открыть через **Open Folder** или аргумент командной строки. При переполнении очереди событий пересканируется только `C:\`, а не все диски.
- **Restart as Administrator** правильно передаёт пути с пробелами, кавычками и `\` на конце, например `"D:\My Work\"`.
- `Ctrl+C` копирует путь выбранного файла и учитывает событие копирования egui. Если в поле поиска выделен текст, копируется этот текст, а не путь.
- **Export Results** показывает ошибку записи в строке состояния.
- Даты файлов до 1970 года сохраняются. Даты ISO 8601 до 1601 года отклоняются, а не превращаются в неверное значение.
- В README убрана ссылка на `dist/everyrust.exe`, которого нет в репозитории. Замер скорости обновлён по данным 0.2.0, описаны `Ctrl+O`, `Enter` и `Esc`.

### English

- Double-click and `Enter` open files through the Windows Shell instead of `cmd`. Before, a file name with `&`, such as `invoice&calc.exe`, could run another command, also with administrator privileges.
- By default, the app indexes only drive `C:\`. Open other drives with **Open Folder** or a command-line argument. When the event queue overflows, only `C:\` is rescanned instead of all drives.
- **Restart as Administrator** passes paths with spaces, quotes, and a trailing `\` correctly, for example `"D:\My Work\"`.
- `Ctrl+C` copies the selected item's path and handles the egui copy event. When text is selected in the search box, `Ctrl+C` copies that text instead of the path.
- **Export Results** shows write errors in the status bar.
- File dates before 1970 are kept. ISO 8601 dates before 1601 are rejected instead of becoming a wrong value.
- The README no longer refers to `dist/everyrust.exe`, which is not in the repository. The benchmark now uses the 0.2.0 measurement, and `Ctrl+O`, `Enter`, and `Esc` are documented.

## 0.2.0

### Русский

- `Del` отправляет выделенный файл в Корзину Windows и сразу убирает его из результатов.
- Мониторинг обновляет индекс файлов любого размера. Снят лимит в 500 МиБ.
- Ускорен первый обход и повторное сканирование. Подпапки и локальные диски обрабатываются через общую очередь. На `C:\Windows` с 212 тыс. записей и прогретым кэшем медианное время сканирования, построения индекса и начальной сортировки составило 387 мс вместо 471 мс (на 18% меньше).
- **Open Folder** открывает Проводник с выделенным файлом, в том числе для путей с пробелами, кириллицей и запятыми.

### English

- Press `Del` to move the selected file to the Windows Recycle Bin and remove it from the results immediately.
- Live indexing tracks files of any size. The 500 MiB limit has been removed.
- Initial scans and rescans use a shared queue for subfolders and local drives. On `C:\Windows` with 212,000 entries and a warm cache, the median time to scan, index, and sort the initial results dropped from 471 ms to 387 ms (18%).
- **Open Folder** selects the file in Explorer, including paths with spaces, Cyrillic characters, and commas.

## 0.1.0

Первый публичный выпуск / First public release. [GitHub release](https://github.com/qveqa/everyrust/releases/tag/v0.1.0)
