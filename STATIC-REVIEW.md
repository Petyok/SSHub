# SSHub: глубокое статическое ревью

**Проверенная версия:** [`7ffee85`](https://github.com/Petyok/SSHub/commit/7ffee857d8e759cde28cbce69900a91995b63a90), v0.23.0. `development` и `main` указывали на этот коммит на старте. Это отчёт по состоянию исходников, не патч к приложению.

## Вердикт

На этом SHA я бы сначала исправил **выбор цели** (SSH, вкладка SFTP и операции с файлами), затем **сохранность credentials и прав файлов**, затем удобство. Не нужен переписанный TUI: чаще всего разные части интерфейса используют разные представления одного хоста, пути или состояния операции.

- **P1** — риск работы не с тем сервером/файлом, изменения хранимых данных или неожиданного разрушительного эффекта; стоит разобрать до следующего релиза.
- **P2** — воспроизводимый по логике функциональный или заметный UX-дефект; **P3** — локальное неудобство/документация.
- Подтверждение по коду не означает, что это уже произошло у пользователя. Условные случаи отмечены. Сборка, TUI, реальные SSH/SFTP-подключения и destructive tests не запускались. Для порта проверили семантику отдельно через локальный `ssh -G` без сети, не приложение целиком.
- Покрытие: терминал/PTY, подключение и effective config, dashboard и пикеры, импорт/профили/SQLite, SFTP/туннели, CLI/установщик/релиз. Разбор делали шесть GPT-6.2 Astra (ultra); часть отправных находок — шесть GPT-6.1 Sol (ultra) до переключения. Это не утверждение, что прочитана каждая строка или покрыты все платформы.

**Первый проход:** 41 находка (6 P1, 30 P2, 5 P3). **Второй проход:** 26 дополнений (3 P1, 23 P2), см. отдельный раздел ниже.

## P1 · 6

### P1-01. Двойной клик по хосту может открыть соседний сервер

Первый клик выделяет строку, от чего длинный список центрируется заново. Второй клик читает те же координаты, а не тот же хост. Для двух соседних серверов с похожими именами это опаснее, чем просто промах выделения.

**Что менять:** Привязать двойной клик к стабильному ID одного хоста; отменять действие, если под вторым кликом уже другой ID. Тест: список длиннее окна, выбор ниже середины, два клика без подключения к реальному хосту. В той же зоне footer «+ add a new host» не исключён из hit-test: на длинном списке клик по footer может выбрать невидимую строку. Регистрировать hit-области по кадру и отделить footer от списка.

[`src/app/mouse.rs:224–270`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/mouse.rs#L224-L270), [`src/app/mouse.rs:401–418`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/mouse.rs#L401-L418), [`src/app/hostlist.rs:27–37`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/hostlist.rs#L27-L37), [`src/app/hostlist.rs:147–153`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/hostlist.rs#L147-L153), [`src/tui/widgets/hosts_panel.rs:416–432`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/widgets/hosts_panel.rs#L416-L432).

### P1-02. Импорт Termius меняет пароль у записи, которую обозначает как пропущенную

Совпадение определяется только по имени. Импорт сохраняет поля существующего SSH-хоста, считает его пропущенным, но может заменить сохранённый пароль данными от другого адреса или пользователя. Для того же аккаунта обновление было намеренным обходом старых проблем keyring; это не повод обновлять любой одноимённый хост. Для identity тоже: совпадение отображаемого имени может перепривязать запись (и зависимые от неё хосты) к другому ключу без сверки отпечатка.

**Что менять:** Различать пропуск, обновление того же аккаунта и конфликт. При конфликте ничего не писать, для обновления дать явный выбор. Проверка на подставном хранилище ключей: одинаковая подпись, разные адреса и аккаунты. Сверять отпечаток ключа и отдельно предлагать ротацию, не менять общую identity по совпадению имени.

[`src/import/termius_csv.rs:311–334`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/import/termius_csv.rs#L311-L334), [`src/import/termius_csv.rs:369–375`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/import/termius_csv.rs#L369-L375), [`src/app/import.rs:95–102`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/import.rs#L95-L102), [`src/import/termius_csv.rs:235–285`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/import/termius_csv.rs#L235-L285).

### P1-03. SFTP-перезапись может потерять права файла

Upload и download создают временный файл с фиксированным или платформенным режимом, а атомарная замена переносит этот режим на итоговый файл. При обычных настройках потеряются биты исполнения или станут шире права у ранее приватного файла.

**Что менять:** Создавать приватный временный файл; до переименования применить выбранные права, по умолчанию не расширять прежние. Зафиксировать политику для нового файла. Проверить штатную перезапись с синтетическими файлами и правами в изоляции.

[`src/sftp/transport.rs:600–644`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/transport.rs#L600-L644), [`src/sftp/transport.rs:660–675`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/transport.rs#L660-L675), [`src/sftp/transport.rs:698–709`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/transport.rs#L698-L709), [`src/sftp/transport.rs:772–825`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/transport.rs#L772-L825).

### P1-04. «SFTP для этого хоста» может открыть окно другого сервера

Если shell активен для одного хоста, а SFTP уже подключён к другому, команда уводит на существующую вкладку, не сверяя хост и не задавая вопрос. Это риск работы не с теми файлами, а не доказательство несанкционированного переноса.

**Что менять:** Не переиспользовать вкладку молча при несовпадении; назвать оба адреса, дать выбрать сохранить текущую очередь или открыть нужный хост.

[`src/keybinds.rs:315–324`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/keybinds.rs#L315-L324), [`src/app/sftp.rs:877–892`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L877-L892), [`src/tui/screens/sftp.rs:261–269`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/screens/sftp.rs#L261-L269).

### P1-05. Удаление из видимой очереди SFTP не отменяет уже отправленную операцию

`u` редактирует очередь интерфейса, а worker уже получил её копию. При работающей пачке запись может исчезнуть с экрана и всё равно выполниться. Отдельно: новая очередь, собранная во время relay, по завершении relay не запускается автоматически, в отличие от обычной пачки.

**Что менять:** Разделить черновик, отправленные и завершённые элементы; отменять только по подтверждённому ID или явно запретить на отправленных. Уравнять поведение relay и обычного завершения.

[`src/app/sftp.rs:299–318`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L299-L318), [`src/app/sftp.rs:1154–1163`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L1154-L1163), [`src/app/sftp.rs:1202–1211`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L1202-L1211), [`src/app/sftp.rs:1387–1397`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L1387-L1397), [`src/app/sftp.rs:1609–1624`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L1609-L1624).

### P1-06. SFTP: рекурсивное удаление не проверяет тип корневого объекта

Защита от следования по ссылкам применяется к дочерним объектам, но не к корневому перед обходом. На серверах, где листинг следует за ссылкой на каталог, удаление может затронуть содержимое другого каталога. Статический условный вывод; реальное удаление не проверялось.

**Что менять:** До обхода проверять сам корневой объект без следования за ссылкой; если тип неизвестен, безопасно отказать. Семантику удаления ссылок проверить изолированно.

[`src/cli/sftp.rs:267–292`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/sftp.rs#L267-L292), [`src/sftp/transport.rs:513–521`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/transport.rs#L513-L521), [`src/sftp/transport.rs:853–877`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/transport.rs#L853-L877).

## P2 · 30

### P2-01. Enter при поиске workspace по точному имени может его перезаписать

Когда уже есть раскладка, сразу над найденным workspace появляется Save, ввод сбрасывает выделение на эту строку, а Enter не спрашивает о замене. Строка подписана; проблема в неудачном действии по умолчанию, а не в скрытой кнопке.

**Что менять:** На точном совпадении по умолчанию открывать; сделать Save As и Replace отдельными действиями. В тесте выбирать сохранённую раскладку из активной, а не с пустого дашборда.

[`src/app/workspaces.rs:73–96`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/workspaces.rs#L73-L96), [`src/app/workspaces.rs:114–126`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/workspaces.rs#L114-L126), [`src/app/session_picker.rs:284–307`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/session_picker.rs#L284-L307), [`src/store/workspaces.rs:32–42`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/workspaces.rs#L32-L42), [`src/app/tests/workspaces.rs:70–82`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/tests/workspaces.rs#L70-L82).

### P2-02. Явный порт 22 проигрывает настройкам OpenSSH

SSHub передаёт вычисленный порт в модель, но только `22` выбрасывает из аргументов SSH. В результате интерфейс может показывать `22`, а подключение пойдёт на другой настроенный порт. Запуск сохранённого OpenSSH alias должен по-прежнему наследовать свой конфиг. Отдельные пути для туннеля и экспорта отбрасывают 22 так же. Экспорт также не фиксирует отрицательный ForwardAgent, хотя заявляет перенос эффективных параметров.

**Что менять:** Для явно вычисленного порта передавать его независимо от числа. Sol подтвердил эффект локальным `ssh -G` без сети; полезен регрессионный тест на реальном OpenSSH с временным конфигом.

[`src/app/util.rs:454–463`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/util.rs#L454-L463), [`src/ssh/host.rs:34–43`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/ssh/host.rs#L34-L43), [`src/tunnel/spawn.rs:74–80`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tunnel/spawn.rs#L74-L80), [`src/ssh/export.rs:108–145`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/ssh/export.rs#L108-L145).

### P2-03. Проверка и запуск OpenSSH читают разные конфиги в профиле по умолчанию

Resolver добавляет `-F` всегда, запуск для нативного пути специально опускает этот аргумент. Значит настройки, заданные только в системном конфиге, могут быть видны при запуске, но не при вычислении адреса и порта или импорте. Для явно заданного файла такое расхождение не следует из кода. В режиме ad hoc TUI, напротив, выбранный профильный SSH-конфиг не прокладывается до процесса.

**Что менять:** Вынести политику выбора файлов в общий помощник для launcher и resolver; проверить эквивалентность команд без установки соединения.

[`src/ssh/resolver.rs:65–76`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/ssh/resolver.rs#L65-L76), [`src/ssh/host.rs:131–176`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/ssh/host.rs#L131-L176), [`src/app/adhoc.rs:130–185`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/adhoc.rs#L130-L185).

### P2-04. Миграция профиля может изменить унаследованные параметры подключения

Мастер по умолчанию предлагает только группы, где хост состоит непосредственно. Без родительской группы перенос выравнивает дерево и копирует незаполненные поля хоста как есть. Настройки из родителя не сохраняются сами собой.

**Что менять:** Включать родительскую цепочку в план или показывать, какие эффективные настройки изменятся, с возможностью закрепить их в хосте. Проверить два уровня групп и унаследованные настройки.

[`src/app/profile_migration.rs:185–210`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/profile_migration.rs#L185-L210), [`src/store/transfer.rs:882–900`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/transfer.rs#L882-L900), [`src/store/transfer.rs:1009–1030`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/transfer.rs#L1009-L1030), [`src/store/group_defaults.rs:91–100`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/group_defaults.rs#L91-L100).

### P2-05. Удаление identity не учитывает назначение по умолчанию у группы

Обычный guard проверяет только прямые ссылки хостов. При удалении identity, которой пользуются через группу, внешний ключ обнуляет настройку; следующие подключения могут использовать другой ключ или перестать работать.

**Что менять:** Проверить обе категории ссылок и удалить в одной транзакции; в отказе назвать затронутые группы. В коде переноса уже имеется отдельная проверка групповых ссылок.

[`src/store/identities.rs:105–125`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/identities.rs#L105-L125), [`src/store/identities.rs:174–185`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/identities.rs#L174-L185), [`src/store/migrate.rs:18–24`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/migrate.rs#L18-L24), [`src/store/transfer.rs:1415–1424`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/transfer.rs#L1415-L1424).

### P2-06. SFTP пробует только первый адрес из DNS

Если первый адрес недоступен, рабочий второй IPv4/IPv6 не пробуется. Поэтому обычная SSH-сессия может работать, а SFTP на тот же сервер не открывается.

**Что менять:** Пробовать кандидатов в пределах общего таймаута, сохранять осмысленную причину ошибки.

[`src/sftp/transport.rs:407–421`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/transport.rs#L407-L421).

### P2-07. TUI ошибочно отказывается запускать работающий SSH, если нет `which`

Неудача запуска вспомогательной утилиты трактуется как отсутствие SSH/Mosh. CLI в этой же ситуации пробует запустить целевую программу, как и следует. Аналогичная проверка в запуске локальной оболочки может блокировать и её.

**Что менять:** Использовать ошибку фактического spawn либо сделать одинаковую необязательную проверку. Тест: отдельный PATH с подставным ssh и без which.

[`src/app/connect.rs:76–99`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/connect.rs#L76-L99), [`src/cli/host.rs:184–197`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/host.rs#L184-L197), [`src/app/session_spawn.rs:26–45`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/session_spawn.rs#L26-L45).

### P2-08. Копирование после автопрокрутки меняет логические строки

Короткое выделение учитывает мягкий перенос, а выделение за границей экрана вставляет LF после каждой экранной строки. Скопированная длинная команда или строка лога меняется в зависимости от размера окна.

**Что менять:** Объединить обе ветки формированием текста с учётом soft-wrap. Сравнить буфер обмена для двух размеров окна, не отправляя скопированный текст в shell.

[`src/session/mod.rs:468–477`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/mod.rs#L468-L477), [`src/session/mod.rs:491–523`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/mod.rs#L491-L523).

### P2-09. Часть сочетаний уходит в PTY как клавиша без модификатора

Для Backspace, Delete, Insert, PageUp/PageDown и F-клавиш кодер не использует переданные модификаторы, хотя для стрелок делает это. Приложения в терминале получают другое действие.

**Что менять:** Проверить реальные соглашения xterm/OpenSSH-терминала, добавить таблицу тестов по поддерживаемым сочетаниям и оставить штатные бинды SSHub неповреждёнными.

[`src/session/keys.rs:17–42`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/keys.rs#L17-L42), [`src/app/session.rs:147–156`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/session.rs#L147-L156).

### P2-10. Поиск и фильтр по тегам оставляют найденный хост под свёрнутой группой

Отфильтрованные совпадения считаются, но навигация снова применяет сохранённые состояния свёртки. Результат приходится искать, вручную разворачивая группы.

**Что менять:** На время фильтра раскрывать путь к совпадениям, сохраняя исходное состояние для выхода из поиска.

[`src/app/hostlist.rs:646–660`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/hostlist.rs#L646-L660), [`src/app/hostlist.rs:684–706`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/hostlist.rs#L684-L706), [`src/app/keys.rs:868–878`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/keys.rs#L868-L878).

### P2-11. Справка учит нажимать старые клавиши после переназначения

Внутренняя справка рисует статические подписи для поиска и Quick Connect, а runtime использует пользовательские keybinds; фильтр справки тоже смотрит в старые названия. Профили уже передают настоящее сочетание.

**Что менять:** Общий источник `KeyAction` и контекста для справки, подсказок и поиска. Проверить изменённый и отключённый бинд.

[`src/tui/screens/help.rs:417–429`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/screens/help.rs#L417-L429), [`src/tui/screens/help.rs:787–825`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/screens/help.rs#L787-L825), [`src/app/keys.rs:542–550`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/keys.rs#L542-L550).

### P2-12. `sshub <команда> --help` требует рабочую конфигурацию и открывает БД

Инвентарные и другие команды сначала выбирают профиль, грузят конфиг, открывают БД, только потом разбирают запрос справки. Диагностическая команда ломается на повреждённом профиле и может создавать его файлы. Общая справка и отдельный theme-путь не затронуты.

**Что менять:** Ранняя диспетчеризация справки до bootstrap; не потерять правило `exec` о флагах после `--`.

[`src/main.rs:92–97`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/main.rs#L92-L97), [`src/cli/mod.rs:47–60`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/mod.rs#L47-L60), [`src/cli/context.rs:31–51`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/context.rs#L31-L51).

### P2-13. Неудачный `host edit` всё равно изменяет часть записи

Поля хоста и, если передан, секрет сохраняются прежде, чем CLI разрешит имена новых групп. Ошибка группы возвращает ненулевой код, но не отменяет прежнюю запись.

**Что менять:** Валидация ссылок до записи, поля и членство в одной транзакции, с согласованным откатом записи секрета. Проверять, что неудачная команда оставляет начальное состояние.

[`src/cli/host.rs:572–586`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/host.rs#L572-L586), [`src/cli/host.rs:815–819`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/host.rs#L815-L819).

### P2-14. Удалённый alias остаётся в списке и меняет адрес

Пересинхронизация пытается разрешить имя всех ранее импортированных записей и верит успешному `ssh -G`. Команда успешно принимает и обычное имя без блока alias. При удалении или переименовании alias сохранённая запись остаётся доступной и может использовать голое имя плюс настройки по умолчанию.

**Что менять:** Не менять endpoint при исчезновении записи без явного решения; отметить как отсоединённую, сохранив метки и заметки. Тестировать исчезновение и переименование.

[`src/ssh/import.rs:23–45`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/ssh/import.rs#L23-L45), [`src/ssh/resolver.rs:65–85`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/ssh/resolver.rs#L65-L85), [`src/hosts/loader.rs:17–33`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/hosts/loader.rs#L17-L33).

### P2-15. Нормальный выход из локальной оболочки выглядит как ошибка соединения

У локальной оболочки нет признака успешной SSH-аутентификации. Render после выхода смотрит именно на этот признак, поэтому замороженный экран скрывается и может быть заменён сообщением о неудачном подключении.

**Что менять:** Разделить успешный запуск локального процесса и SSH-аутентификацию. Сохранить финальный экран, показать нейтральное завершение.

[`src/app/session_spawn.rs:64–76`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/session_spawn.rs#L64-L76), [`src/session/mod.rs:767–782`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/mod.rs#L767-L782), [`src/session/render.rs:75–80`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/render.rs#L75-L80), [`src/session/render.rs:745–756`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/render.rs#L745-L756).

### P2-16. Попытка пролистать завершившуюся SSH-сессию клавиатурой закрывает её

Для подключённой сессии последний экран сохраняется, но клавиатурная проверка завершения закрывает вкладку раньше ветки scrollback. Колесо мыши продолжает скроллить.

**Что менять:** Оставить доступными навигацию и копирование после выхода; закрывать по отдельному действию.

[`src/session/render.rs:75–80`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/render.rs#L75-L80), [`src/app/session.rs:96–114`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/session.rs#L96-L114), [`src/app/session.rs:130–145`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/session.rs#L130-L145), [`src/app/session.rs:709–710`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/session.rs#L709-L710).

### P2-17. Туннель не повторяет настройки SSH-сертификата из identity

Интерактивный SSH передаёт путь к сертификату; туннель — только путь к ключу. Это ломает конфигурации с отдельным путём к сертификату, если он не находится автоматически и не задан в внешнем конфиге.

**Что менять:** Один сборщик общих транспортных параметров с отдельными флагами туннеля. Сопоставить обе команды через тест argv.

[`src/app/util.rs:467–476`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/util.rs#L467-L476), [`src/ssh/host.rs:45–53`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/ssh/host.rs#L45-L53), [`src/tunnel/spawn.rs:87–96`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tunnel/spawn.rs#L87-L96).

### P2-18. Удаление профиля не сообщает о неполной очистке keyring

Удаление файлов и записи профиля может завершиться, когда хранилище ключей недоступно. Ошибки чтения списка и ошибки удаления секретов отбрасываются; по результату нельзя понять, нужно ли повторить очистку.

**Что менять:** Вернуть отдельно статусы удаления профиля и чистки секретов; сохранить только идентификаторы для повторной попытки, не данные секретов.

[`src/profile/mod.rs:880–901`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/profile/mod.rs#L880-L901), [`src/profile/mod.rs:917–923`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/profile/mod.rs#L917-L923), [`src/profile/mod.rs:971–975`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/profile/mod.rs#L971-L975).

### P2-19. Запуск второго экземпляра может помешать удалению профиля

Удаление защищено блокировкой состояния, но обычный startup выполняет recovery staged-каталогов вне той же блокировки. При совпадении по времени recovery может восстановить каталог из ещё не законченного удаления, оставив его вне реестра, либо вмешаться в очистку.

**Что менять:** Сериализовать recovery и смену состояния одной блокировкой. Проверка: только изолированные профили, два процесса и управляемые точки синхронизации.

[`src/profile/mod.rs:514`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/profile/mod.rs#L514), [`src/profile/mod.rs:609–611`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/profile/mod.rs#L609-L611), [`src/profile/mod.rs:643–664`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/profile/mod.rs#L643-L664), [`src/profile/mod.rs:827–883`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/profile/mod.rs#L827-L883).

### P2-20. SFTP использует отформатированное имя как реальный путь

Невалидный UTF-8 в допустимом имени файла Unix заменяется при построении видимой строки. Она же затем идёт в вычисление путей переноса, переименования и удаления. В лучшем случае файл недоступен, в худшем выбранное имя совпадает с другим файлом.

**Что менять:** Хранить исходный `OsString` или `PathBuf`; строку с заменами использовать только для вывода; показывать, когда подписи совпадают.

[`src/app/sftp.rs:365–390`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L365-L390), [`src/app/sftp.rs:1664–1669`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L1664-L1669), [`src/sftp/transport.rs:459–471`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/transport.rs#L459-L471), [`src/sftp/model.rs:544–582`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/model.rs#L544-L582).

### P2-21. Конфликт пользовательских биндов проверяется не по реальным режимам

Действия относятся к режиму по префиксу имени. Например, Workspaces доступен в сессии, но для проверки коллизий относится к dashboard. Редактор разрешает пару, где более ранний обработчик поглощает второе действие.

**Что менять:** Описать режимы действия явно, проверять пересечение контекстов и порядок диспетчеризации.

[`src/app/keys.rs:17–29`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/keys.rs#L17-L29), [`src/app/keys.rs:1484–1496`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/keys.rs#L1484-L1496), [`src/app/session.rs:29–52`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/session.rs#L29-L52).

### P2-22. Поиск Audit скрывает совпадения старше последних 500 записей

Сначала берётся максимум 500 последних событий в выбранном диапазоне, и только они участвуют в поиске. Надпись «No events match the filter» не сообщает об ограничении. Сами записи при этом не удалены.

**Что менять:** Пагинация или полнообъёмный фильтр; если остаётся ограничение, честно показывать область поиска и давать загрузить ещё.

[`src/app/audit.rs:147–172`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/audit.rs#L147-L172), [`src/store/hosts.rs:673–701`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/hosts.rs#L673-L701), [`src/tui/screens/audit.rs:97–106`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/screens/audit.rs#L97-L106).

### P2-23. `db purge` не перечисляет все пользовательские данные, которые удалит

Справка для подтверждения называет хосты, группы, identities, тоннели, аудит и credentials, но операция удаляет целиком БД, где также лежат сниппеты и сохранённые workspaces.

**Что менять:** Перед подтверждением вывести полный список категорий и предложить понятный путь к резервной копии. Не выполнять purge в рабочем профиле для теста.

[`src/main.rs:117–125`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/main.rs#L117-L125), [`src/store/migrate.rs:621–629`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/migrate.rs#L621-L629), [`src/store/migrate.rs:832–838`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/migrate.rs#L832-L838), [`src/lib.rs:148–159`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/lib.rs#L148-L159).

### P2-24. Очистка миграционных бэкапов может удалить файл с ручным именем

Ротация отбирает по одному префиксу, некорректный суффикс сортирует как старый timestamp, затем удаляет всё сверх лимита. Ручная копия с таким префиксом попадает под автоматическую ротацию.

**Что менять:** Разнести автоматические снимки и пользовательские копии либо допускать только полное собственное имя и обычный файл.

[`src/store/migrate.rs:116–140`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/migrate.rs#L116-L140).

### P2-25. SFTP не предупреждает, когда не поддерживает настроенный маршрут

Проверка возможностей SFTP охватывает ProxyJump, но не все маршруты из OpenSSH-конфига. В конкретном случае SSH и SFTP могут выбрать разные маршруты вместо явного сообщения об ограничении.

**Что менять:** Использовать общую модель разрешённого маршрута и отклонять неподдерживаемый до соединения.

[`src/sftp/transport.rs:69–76`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/transport.rs#L69-L76), [`src/sftp/transport.rs:404–419`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/transport.rs#L404-L419), [`src/app/test_connect.rs:547–553`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/test_connect.rs#L547-L553).

### P2-26. Журнал может записать бастион как `direct`, а неудачный вход как недавнее соединение

CLI использует разрешённое наследование при подключении, но пишет отдельные поля из исходной записи. Кроме того, запись recents может обновляться от попытки, а не успешной аутентификации. Сами коды завершения CLI при этом не обязательно неверны.

**Что менять:** Отдельные поля последней попытки и последнего подключения; для аудита брать тот же resolved endpoint, что использовал launcher.

[`src/cli/host.rs:157–171`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/host.rs#L157-L171), [`src/cli/host.rs:253–289`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/host.rs#L253-L289), [`src/cli/host.rs:303–323`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/host.rs#L303-L323), [`src/app/connect.rs:204–254`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/connect.rs#L204-L254).

### P2-27. Фильтр по тегам может менять не тот тег после ввода

Активный тег, который не совпадает с запросом, сохраняется в списке. При этом ввод выбирает первую строку после «all», которая может быть старым тегом, а не совпадением. Enter закрывает фильтр без нужного изменения, Space может снять старый тег.

**Что менять:** Отделить закреплённые активные теги от совпадений и в первую очередь выделять совпадение. Регрессионный тест с уже активным тегом.

[`src/app/tags.rs:14–30`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/tags.rs#L14-L30), [`src/app/tags.rs:48–86`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/tags.rs#L48-L86), [`src/app/tags.rs:105–128`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/tags.rs#L105-L128).

### P2-28. Активный хост может исчезнуть со строки вкладок терминала

При нескольких вкладках единичный endpoint заменяется полосой, которую рисуют с первого элемента без прокрутки. При длинной ленте активная вкладка справа не видна — остаются названия других сессий.

**Что менять:** Активный endpoint не должен вытесняться соседями; прокручивать, сокращать неактивные подписи и обозначать скрытые вкладки.

[`src/session/render.rs:316–350`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/render.rs#L316-L350), [`src/session/render.rs:399–404`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/render.rs#L399-L404).

### P2-29. В отдельных разбиениях PTY-потока upstream-парсер может терять символы

Поток обрабатывается по кускам чтения; pinned `vte` в ветке неполного UTF-8 учитывает потребление всех валидных байтов, хотя печатает один символ. Существующая проверка подаёт одинаковые разбиения в обе сравниваемые реализации, так что не обнаруживает общего дефекта. Вывод из кода зависимости, не результат запущенного replay.

**Что менять:** Тест на равенство целого и раздробленного нормального UTF-8 текста; затем проверенное обновление зависимости или коррекция границ передачи.

[`Cargo.lock:2829–2844`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/Cargo.lock#L2829-L2844), [`src/session/parser.rs:553–590`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/parser.rs#L553-L590), [`src/session/parser.rs:1351–1371`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/parser.rs#L1351-L1371), [внешний источник](https://github.com/alacritty/vte/blob/v0.15.0/src/lib.rs#L668-L702).

### P2-30. Таймаут `sshub exec` не ограничивает подготовку credentials

Таймер запускается после создания SSH-процесса. В функции подготовки даже для хоста без явно нужного пароля используется синхронная инициализация кредитного хранилища; её комментарий сам предупреждает о зависании при заблокированном Secret Service.

**Что менять:** Не обращаться к keyring без необходимости; обеспечить лимит всего вызова, а не только ожидания дочернего процесса.

[`src/cli/exec.rs:106–121`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/exec.rs#L106-L121), [`src/cli/exec.rs:172–218`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/exec.rs#L172-L218), [`src/cli/exec.rs:370–387`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/exec.rs#L370-L387), [`src/cli/context.rs:54–65`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/context.rs#L54-L65).

## P3 · 5

### P3-01. Нельзя зайти в SFTP-ссылку на каталог через Enter

На сервере, который возвращает атрибуты самой ссылки, в списке будет symlink без `is_dir`; обработчик Enter считает его не каталогом. Ссылки типа `current` теряют смысл как навигация.

**Что менять:** Разрешать ссылку только по явному Enter для проверки типа цели, не менять правила рекурсивного обхода/удаления.

[`src/sftp/transport.rs:459–473`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/transport.rs#L459-L473), [`src/sftp/model.rs:494–507`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/model.rs#L494-L507).

### P3-02. Unicode-подсказка терминала неправильно раскладывает символы

Модель выдаёт произвольный Unicode-суффикс, а отрисовка продвигается на одну клетку на скаляр. Для широких символов или комбинируемых знаков это визуальный артефакт, не порча байтов PTY.

**Что менять:** Отрисовывать графемы с учётом ширины и границы pane.

[`src/app/ghost.rs:128–143`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/ghost.rs#L128-L143), [`src/session/render.rs:594–622`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/render.rs#L594-L622).

### P3-03. npm-подсказка отправляет переустанавливать не тот пакет

Загрузчик при отсутствующей опциональной зависимости предлагает пакет `sshub`; фактическое имя обёртки — `sshub-tui`. Команда после установки действительно называется `sshub`.

**Что менять:** Использовать имя wrapper-пакета и указать, что нужны optional dependencies.

[`npm/wrapper/bin/sshub.js:36–43`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/npm/wrapper/bin/sshub.js#L36-L43), [`npm/build.sh:42–46`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/npm/build.sh#L42-L46).

### P3-04. GitHub Release создаётся без текста changelog

Задача скачивает только архивы, но указывает на локальный `CHANGELOG.md` без checkout; у опубликованного v0.23.0 тело пустое. Заметки внутри приложения загружаются иным путём.

**Что менять:** Checkout точного тега в release-job либо передача текста артефактом; проверка непустого тела до публикации.

[`.github/workflows/release.yml:64–91`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/.github/workflows/release.yml#L64-L91), [внешний источник](https://github.com/Petyok/SSHub/releases/tag/v0.23.0).

### P3-05. Вставка текста игнорируется в части поисков SFTP

Обычный ввод в выборе хоста SFTP и фильтре имён поддержан. Обработчик bracketed paste на SFTP-вкладке не направляет текст в эти поля.

**Что менять:** Использовать одинаковую маршрутизацию в активное поле для печати и вставки; протестировать запрос с пробелами и Unicode.

[`src/app/sftp.rs:101–110`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L101-L110), [`src/app/mouse.rs:40–84`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/mouse.rs#L40-L84).

## Как разбить исправления

1. **Действие должно ссылаться на ту же цель, которую показывал экран.** ID хоста между кадрами; ID/endpoint SFTP на видном месте; исходный путь отдельно от подписи. Тесты на узкий терминал, центрирование при клике и повторное открытие SFTP.
2. **Очередь и перезапись не должны давать ложных обещаний.** Проверить переходы staged → dispatched → done и подтверждение отмены. Использовать тестовый транспорт и временные файлы, не свой профиль и не реальные серверы.
3. **Миграция и импорт сначала строят план.** Конфликты хоста, credentials, key fingerprint и inherited defaults показывать до записи; отмена или ошибка не меняют существующую запись.
4. **Один effective connection model.** Свести SSH, alias resolver, tunnel и export к согласованным параметрам. Семантику OpenSSH проверять локальным oracle, без подключений. Audit не должен обещать подтверждённый вход при записи попытки.
5. **Полировка с общей картой действий.** Help, runtime, footer и editor должны согласиться, какая клавиша работает в каком контексте. Оставить завершившиеся терминалы читаемыми и проверять ширину Unicode.

**Следующая проверка:** при разборе P1 начать с поиска контрпримеров и подтверждений в исходниках; отдельные изолированные регрессионные тесты писать в ветках исправлений. Не закрывать дефекты по одному только статическому отчёту.


## Вторая волна: транзакции, модалки, фоновые процессы

Дополнительный проход Astra 6.2 Ultra по той же базе. Никаких новых запусков приложения или подключений; пункты со вторым экземпляром/специфическим окружением условны.

### W2-P1-01. Сброс БД при непроверенной очистке keyring не изолирует остатки credentials

Когда keyring недоступен или старую БД не удалось прочитать, операция предупреждает, но всё равно удаляет БД. После этого старые записи хранилища не изолированы от нового профиля с тем же внутренним пространством. Это риск ошибочной привязки существующих credentials, не подтверждённое использование секрета.

**Что менять:** Не считать очистку успешной без подтверждения, либо атомарно менять поколение пространства credentials при создании новой БД. Проверять подставным keyring, не читать реальные секреты.

[`src/lib.rs:105–159`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/lib.rs#L105-L159), [`src/profile/mod.rs:382–389`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/profile/mod.rs#L382-L389).

### W2-P1-02. План переноса может примениться к записи, не показанной при подтверждении

План для хоста, identity и группы хранит имя, при применении строится свежий снимок и объект ищется по имени заново. Если другой экземпляр между просмотром и подтверждением заменил одноимённую запись, действие может затронуть другую запись. Перепроверка самого свежего снимка это окно не закрывает.

**Что менять:** Хранить ID и версию исходной записи и ID профиля назначения в подтверждённом плане. При расхождении запрашивать новое подтверждение.

[`src/store/transfer.rs:39–54`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/transfer.rs#L39-L54), [`src/store/transfer.rs:608–645`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/transfer.rs#L608-L645), [`src/store/transfer.rs:773–808`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/transfer.rs#L773-L808), [`src/store/transfer.rs:1525–1546`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/transfer.rs#L1525-L1546).

### W2-P1-03. Ошибка при сохранении группы может закрыть весь SSHub с его сессиями

Уникальное имя гарантируется БД. В форме менеджера дубликат может вернуть ошибку записи, которая не остаётся внутри формы: событие поднимается до рантайма и Drop закрывает встроенные сессии. Это не относится к inline-варианту, который умеет переиспользовать имя.

**Что менять:** Перехватывать ошибку SQLite в форме, возвращать введённый черновик и показывать конфликт. Не полагаться только на предварительный поиск дубликата.

[`src/store/migrate.rs:17–20`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/migrate.rs#L17-L20), [`src/app/groups.rs:264–274`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/groups.rs#L264-L274), [`src/app/groups.rs:302–350`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/groups.rs#L302-L350), [`src/lib.rs:583–597`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/lib.rs#L583-L597), [`src/app/mod.rs:1418–1422`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/mod.rs#L1418-L1422).

### W2-P2-01. Подтверждение broadcast обрезает команду и скрывает часть целей

Команда, число и название группы помещаются в одну обрезаемую строку. Список вне режима редактирования не прокручивается, тогда как отправка использует полный текст и все отмеченные узлы. Esc в редакторе не отменяет изменения выбора, хотя так подписан.

**Что менять:** Отдельно показывать число целей; прокручивать полную команду и адреса; Esc восстанавливает предыдущий список или называется «Назад». Не менять механику выполнения при исправлении UX.

[`src/tui/screens/broadcast.rs:779–823`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/screens/broadcast.rs#L779-L823), [`src/tui/screens/broadcast.rs:858–871`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/screens/broadcast.rs#L858-L871), [`src/app/broadcast.rs:467–479`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/broadcast.rs#L467-L479), [`src/app/broadcast.rs:513–546`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/broadcast.rs#L513-L546).

### W2-P2-02. Удаление туннеля из другого окна оставляет работающий проброс без строки управления

CLI останавливает отсоединённый туннель, но локальный дочерний процесс другого TUI не его. При синхронизации обычное исчезновение строки сознательно игнорируется для совместимости со старым редактированием. В итоге процесс продолжает жить до остановки владельца, хотя строки уже нет. Та же проблема возможна при переносе из другого профиля: TUI не проверяет отсоединённые туннели этого профиля, CLI — проверяет.

**Что менять:** Показывать сироту и дать остановить её; разделить версионированные изменения определения и удаление, сверять runtime и БД. Привязать runtime к неизменяемому ID экземпляра, а не полагаться на совпадение номера новой строки со старой.

[`src/app/tunnels.rs:829–850`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/tunnels.rs#L829-L850), [`src/cli/tunnel.rs:169–179`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/tunnel.rs#L169-L179), [`src/tui/screens/tunnels.rs:125–131`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/screens/tunnels.rs#L125-L131), [`src/tunnel/mod.rs:624–629`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tunnel/mod.rs#L624-L629), [`src/app/profile_transfer.rs:572–587`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/profile_transfer.rs#L572-L587), [`src/store/transfer.rs:1599–1614`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/transfer.rs#L1599-L1614), [`src/cli/transfer.rs:346–364`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/transfer.rs#L346-L364).

### W2-P2-03. Диалог авторизации фоновой сессии может вытеснить другой терминал в split

Проверка фона может открыть общий AuthPrompt, сменив активную сессию. Синхронизация панелей ставит эту сессию вместо видимой в активной панели, если её не было в раскладке. Закрытие диалога не возвращает предыдущую раскладку.

**Что менять:** Копить ожидающие prompts на вкладке и привязывать подтверждение к выбору сессии. Восстанавливать фокус и pane layout при выходе.

[`src/app/auth.rs:23–29`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/auth.rs#L23-L29), [`src/app/auth.rs:70–82`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/auth.rs#L70-L82), [`src/app/auth.rs:128–143`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/auth.rs#L128-L143), [`src/lib.rs:417–423`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/lib.rs#L417-L423), [`src/app/panes.rs:336–370`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/panes.rs#L336-L370).

### W2-P2-04. Move удаляет сохранённую историю команд хоста без отдельного предупреждения

История зависит от строки хоста; перенос умеет копировать выбранный audit, но не эту отдельную историю. При удалении оригинала записи истории удаляются вместе с ним.

**Что менять:** Явно указывать объём удаляемой истории перед подтверждением и предложить перенос как отдельную опцию, сохраняя приватность.

[`src/store/migrate.rs:221–229`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/migrate.rs#L221-L229), [`src/store/transfer.rs:1168–1193`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/transfer.rs#L1168-L1193), [`src/store/transfer.rs:1581–1597`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/transfer.rs#L1581-L1597).

### W2-P2-05. Неверный локальный флаг `exec` может быть проигнорирован перед `--`

Проверка неизвестных флагов работает только без разделителя; с разделителем остаток параметров отбрасывается. В частности, нераспознанная запись таймаута может оставить запуск без ожидаемого дедлайна.

**Что менять:** Строго разбирать все аргументы до разделителя, включая количество целевых имён, до запуска команды.

[`src/cli/exec.rs:43–88`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/exec.rs#L43-L88), [`src/cli/parse.rs:41–48`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/parse.rs#L41-L48), [`src/cli/parse.rs:95–100`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/parse.rs#L95-L100).

### W2-P2-06. Старое окно может перезаписать более новую установленную версию

Проверка использует версию запущенного бинарника, а обновление применяет закэшированную цель к текущему файлу. Если другое окно уже установило более свежий релиз, у старого окна нет финальной сверки перед заменой.

**Что менять:** Защитить commit обновления блокировкой экземпляра установки, заново проверять версию на диске непосредственно перед заменой.

[`src/update.rs:29–34`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/update.rs#L29-L34), [`src/app/update.rs:50–65`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/update.rs#L50-L65), [`src/update.rs:327–339`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/update.rs#L327-L339).

### W2-P2-07. Локальная npm-установка может сообщить об обновлении чужого экземпляра

Обёртка выставляет npm-канал независимо от области установки. Обновляющий код вызывает глобальный install, а локальная копия из проекта остаётся прежней.

**Что менять:** Различать local/global/ephemeral, показывать подходящую команду обновления для локальной копии, проверять итоговую версию конкретной установки.

[`npm/wrapper/bin/sshub.js:62–65`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/npm/wrapper/bin/sshub.js#L62-L65), [`src/update.rs:160–215`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/update.rs#L160-L215), [`src/app/update.rs:116–118`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/update.rs#L116-L118).

### W2-P2-08. Туннель может показать готовность до успешного соединения и бесконечно сбрасывать ретраи

Признак стабильности основывается на длительности процесса, а не на готовности проброса. Пороги стабильности и таймаут подключения допускают долго падающие попытки, которые каждый раз сбрасывают счётчик.

**Что менять:** Состояния «запущен» и «готов» должны быть разными. Сбрасывать серию ошибок только при подтверждённой готовности.

[`src/tunnel/mod.rs:299–339`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tunnel/mod.rs#L299-L339), [`src/tunnel/mod.rs:367–373`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tunnel/mod.rs#L367-L373), [`src/config.rs:148–205`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/config.rs#L148-L205), [`src/tunnel/spawn.rs:130–144`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tunnel/spawn.rs#L130-L144).

### W2-P2-09. Вставка в не-текстовое поле может выполнить действие клавиатуры

Bracketed paste разбивается на обычные события клавиш в ряде форм. Когда активно переключаемое поле, пробел меняет значение или выбранный тег вместо вставки текста.

**Что менять:** Вставлять атомарно в конкретное текстовое поле, игнорировать вне него; проверять текущий фокус и тип поля.

[`src/app/mouse.rs:38–62`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/mouse.rs#L38-L62), [`src/app/mouse.rs:104–112`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/mouse.rs#L104-L112), [`src/app/tags.rs:88–92`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/tags.rs#L88-L92), [`src/app/host_form.rs:473–479`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/host_form.rs#L473-L479).

### W2-P2-10. Сбой записи секрета назначения может стать потерей в Move

Запись в хранилище назначения не перепроверяется чтением с последующим сравнением. Если backend сообщит успех без сохранения, Move может удалить уже рабочую исходную запись. Сам проект в другом импортере обрабатывает такую ошибку backend явно.

**Что менять:** До фиксации Move проверять наличие результата через тот же backend; при сомнении оставить оригинал. Тест только на фальшивом хранилище.

[`src/store/transfer.rs:374–395`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/transfer.rs#L374-L395), [`src/store/transfer.rs:1226–1237`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/transfer.rs#L1226-L1237), [`src/import/termius_csv.rs:395–414`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/import/termius_csv.rs#L395-L414).

### W2-P2-11. Откат Move не сверяет изменения уже появившегося назначения

Часть данных назначения становится доступна до конца переноса. При сбое поздней очистки компенсация удаляет по ID без ревизии, поэтому одновременная правка уже созданной записи не защищена.

**Что менять:** Скрыть staged записи до завершения или сравнивать ревизии перед компенсацией; конфликт отдать пользователю, а не удалять изменённое.

[`src/store/transfer.rs:1211–1217`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/transfer.rs#L1211-L1217), [`src/store/transfer.rs:1302–1323`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/transfer.rs#L1302-L1323), [`src/store/transfer.rs:1362–1382`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/transfer.rs#L1362-L1382).

### W2-P2-12. Cancel broadcast показан на вкладках, где не работает

Footer рисует действие глобально, но обработчик вызывается на Hosts и Map, не на остальных вкладках. Выход из окна также не равен гарантированной отмене уже запущенной работы.

**Что менять:** Одна маршрутизация Cancel до диспетчеризации вкладок с защитой ввода, явный статус «запрошена отмена», аккуратное закрытие активного запуска и завершение локальных дочерних процессов.

[`src/app/keys.rs:295–323`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/keys.rs#L295-L323), [`src/app/keys.rs:342–351`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/keys.rs#L342-L351), [`src/app/network_map.rs:860–870`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/network_map.rs#L860-L870), [`src/tui/mod.rs:1691–1707`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/mod.rs#L1691-L1707), [`src/broadcast/mod.rs:161–169`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/broadcast/mod.rs#L161-L169), [`src/lib.rs:532–535`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/lib.rs#L532-L535).

### W2-P2-13. Broadcast подготавливает credentials до подтверждения целей

Выбор группы синхронно разрешает учётные данные её кандидатов, пока пользователь ещё не исключил лишние узлы и не подтвердил запуск. Значит не относящийся к итоговому запуску кандидат тоже может задержать TUI.

**Что менять:** Для preview строить список без секретов; готовить их только для утверждённых целей в фоновой работе с ясной ошибкой.

[`src/app/broadcast.rs:284–383`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/broadcast.rs#L284-L383), [`src/app/util.rs:29–51`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/util.rs#L29-L51), [`src/app/util.rs:125–139`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/util.rs#L125-L139).

### W2-P2-14. TUI пишет `ok` для `exec` сразу после локального запуска процесса

CLI хранит `launched` после spawn и не дописывает исход команды. TUI отображает это значение как зелёное `ok`, даже если команда дальше закончилась с ошибкой или таймаутом.

**Что менять:** Показывать «запущено» как незавершённый статус и регистрировать итог отдельно. Сообщения удалённого stderr сохранять только по осознанному выбору: там может быть лишняя чувствительная информация.

[`src/cli/exec.rs:173–195`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/exec.rs#L173-L195), [`src/cli/exec.rs:215–252`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/exec.rs#L215-L252), [`src/tui/screens/audit.rs:317–319`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/screens/audit.rs#L317-L319), [`src/app/broadcast.rs:687–715`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/broadcast.rs#L687-L715).

### W2-P2-15. Обычный ввод и вставка могут исчезнуть без ошибки в терминале

Обработчик при ошибке записи инвалидирует историю, но не говорит о потерянном вводе. Внутренний писатель допускает переполненную очередь и отсоединение.

**Что менять:** Не повторять ввод вслепую; один видимый, ограниченный по частоте индикатор состояния записи на нужной вкладке.

[`src/app/session.rs:147–160`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/session.rs#L147-L160), [`src/app/mouse.rs:15–21`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/mouse.rs#L15-L21), [`src/session/pty.rs:437–453`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/pty.rs#L437-L453).

### W2-P2-16. Лимит попыток MFA считает вопросы одной нормальной авторизации

Для одного процесса не-host-key вопросы делят общий лимит. Многошаговый keyboard-interactive диалог может упереться в лимит, ещё не получив ни одной серверной ошибки.

**Что менять:** Разделить число шагов и попыток, оставить отдельный ограничитель времени и общий лимит на случай зависания. Проверять синтетические вопросы, не подключение.

[`src/session/interactive_auth.rs:126–155`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/interactive_auth.rs#L126-L155), [`src/app/auth.rs:360–379`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/auth.rs#L360-L379).

### W2-P2-17. Пикер группы или identity может применить строку вне видимой части

Отображение всегда берёт первые строки доступной высоты, логика выбора двигается по полному списку. Enter или Space меняет черновик по невидимой строке.

**Что менять:** Связать видимую область с выбранной строкой и рисовать указатель прокрутки; использовать уже применяемый stateful picker.

[`src/tui/screens/field_picker.rs:59–74`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/screens/field_picker.rs#L59-L74), [`src/tui/screens/field_picker.rs:104–111`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/screens/field_picker.rs#L104-L111), [`src/app/field_picker.rs:98–117`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/field_picker.rs#L98-L117), [`src/app/field_picker.rs:137–163`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/field_picker.rs#L137-L163).

### W2-P2-18. Во время прокрутки клик по карточке Keys может выбрать другую identity

Рендер использует фактическое плавное смещение, а mouse hit-test — расчёт конечной строки. Пока анимация не дошла до цели, прямоугольник и ID расходятся.

**Что менять:** Последний отрисованный кадр должен отдавать clipped hit-зоны со стабильными ID; пробелы между карточками не активны.

[`src/tui/screens/keys.rs:168–202`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/screens/keys.rs#L168-L202), [`src/app/mouse.rs:308–344`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/mouse.rs#L308-L344).

### W2-P2-19. Зум логов может пропустить Enter до скрытого хоста

При полноэкранных Auth/SSH logs список хостов скрыт. Mouse events там ограничены, но Enter вне двух специальных панелей может пройти в общий хостовый обработчик. Delete не удаляет сразу, но открывает неуместное подтверждение.

**Что менять:** Обрабатывать хостовые действия только в контексте соответствующей видимой панели; добавить проверку Modal/zoom + Enter.

[`src/tui/mod.rs:2356–2369`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/mod.rs#L2356-L2369), [`src/app/mouse.rs:134–146`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/mouse.rs#L134-L146), [`src/app/keys.rs:383–389`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/keys.rs#L383-L389), [`src/app/keys.rs:449–456`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/keys.rs#L449-L456).

### W2-P2-20. Сохранение большого SSH-конфига синхронно перебирает алиасы на UI-потоке

Watcher вызывает reload внутри UI-цикла; для импортированных и прочих legacy alias по одному запускается resolver с ожиданием процесса. Это путь с затратами, растущими с числом алиасов, без измеренного времени фриза.

**Что менять:** Перенести вычисление снимка в worker, отменять устаревшее при повторном сохранении; сделать измерение на синтетическом inventory.

[`src/lib.rs:602–610`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/lib.rs#L602-L610), [`src/hosts/loader.rs:17–42`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/hosts/loader.rs#L17-L42), [`src/ssh/import.rs:23–39`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/ssh/import.rs#L23-L39), [`src/ssh/resolver.rs:65–76`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/ssh/resolver.rs#L65-L76).

### W2-P2-21. На macOS локальные рецепты install/uninstall используют несовместимые флаги

Рецепт установки использует GNU-вариант `install -D`, хотя реализация Apple понимает `-D` иначе. Рецепт удаления использует GNU-вариант редактирования `sed` на месте. В результате документация предлагает неподходящий путь на поддерживаемой платформе.

**Что менять:** Перейти на `mkdir -p`, переносимый `install -m`, безопасную правку конфигов через временный файл; проверить штатный macOS на изолированном HOME.

[`Justfile:384–415`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/Justfile#L384-L415), [`README.md:208`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/README.md#L208), [внешний источник](https://github.com/apple-oss-distributions/file_cmds/blob/main/install/install.1).

### W2-P2-22. Нативный CLI создаёт пробросы с неприменимым портом назначения

В CLI пустое или некорректное поле падает в `0`, которое сохраняется для L/R и уходит в аргументы OpenSSH. В TUI есть другая проверка и другая политика значения по умолчанию. Порт прослушивания — отдельное поле; эта находка только о порте назначения.

**Что менять:** Валидировать тип и диапазон до записи с общей политикой CLI и TUI; аккуратно форматировать IPv6-адреса.

[`src/cli/tunnel.rs:138–165`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/tunnel.rs#L138-L165), [`src/app/tunnels.rs:575–591`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/tunnels.rs#L575-L591), [`src/tunnel/spawn.rs:56–72`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tunnel/spawn.rs#L56-L72).

### W2-P2-23. Автоматика подключения может принять ошибку SSH-мультиплексора за успех

Проверка готовности ищет общий идентификатор функции в отладочном потоке, хотя им маркируются и ошибки. Это может рано скрыть ход подключения и начать операции, рассчитанные на готовую сессию.

**Что менять:** Распознавать точный признак успеха, покрыть парой позитивного и негативного синтетических логов.

[`src/session/mod.rs:963–975`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/mod.rs#L963-L975), [`src/session/mod.rs:1466–1476`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/mod.rs#L1466-L1476), [`src/lib.rs:449–451`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/lib.rs#L449-L451), [внешний источник](https://github.com/openssh/openssh-portable/blob/V_10_5_P1/mux.c#L2053-L2088).
