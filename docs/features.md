# Функции

Этап описан в [plan.md](plan.md). Экран открывается ссылкой. DB: есть в документации DBeaver, DG: есть в документации DataGrip. Пусто: в прочитанных страницах не нашлось, это не значит, что функции там нет.

## Проекты и соединения

| Функция | Этап | Где есть | Экран |
|---|---|---|---|
| Несколько проектов, переключатель | 1A | DB, DG | [projects](mockups/index.html#projects) |
| Несколько баз разных СУБД в проекте | 1A | DB, DG | [data](mockups/index.html#data) |
| Форма соединения, проверка, вставка URL, открытие файла SQLite | 1A | DB, DG | [connect](mockups/index.html#connect), [empty](mockups/index.html#empty) |
| Запуск сразу с базой: `unidb --db postgres://…` или `unidb --db ./till.db`, без проекта, потом «Save to project»; пароль спрашивается, тип выбирается, скретчпад свой | 1A | | [quick](mockups/index.html#quick), [signin](mockups/index.html#signin) |
| Пароли в системном хранилище | 1A | | [connect](mockups/index.html#connect) |
| Цель соединения изменилась в git, проект просит ключ | 1A | | [changed](mockups/index.html#changed), [keyfile](mockups/index.html#keyfile) |
| Типы local, staging, production | 1A | DB | [connect](mockups/index.html#connect) |
| TLS: проверка CA и имени, свои сертификаты | 1A | DG | [connect](mockups/index.html#connect) |
| Вход по клиентскому сертификату, файлы выбираются в диалоге | 1A | DG | [connect](mockups/index.html#connect) |
| Туннель SSH: агент, ключ, пароль, jump host, проверка по шагам | 1B | DB, DG | [ssh](mockups/index.html#ssh), [offline](mockups/index.html#offline) |
| Сервер недоступен: пометка в дереве, причина во вкладке, «Reconnect» | 1B | | [offline](mockups/index.html#offline) |
| SQLite на удалённом хосте | 1B | | [remote](mockups/index.html#remote) |
| Импорт соединений из DBeaver и DataGrip, без паролей | 3 | | [empty](mockups/index.html#empty) |

## Безопасность

| Функция | Этап | Где есть | Экран |
|---|---|---|---|
| Read-only на соединении, разрешение записи для одной вкладки | 1A | DB | [readonly](mockups/index.html#readonly), [unlock](mockups/index.html#unlock) |
| SQL для роли только на чтение | 1A | | [connect](mockups/index.html#connect) |
| Транзакции: авто и ручной commit, откат по простою, упавшая транзакция | 1C | DB, DG | [tx](mockups/index.html#tx), [txfailed](mockups/index.html#txfailed) |
| Обрыв во время commit | 1C | | [unknown](mockups/index.html#unknown) |
| Выход с открытой транзакцией и правками | 1C | | [closing](mockups/index.html#closing) |
| Подтверждение `update` и `delete` без `where` | 1C | DB | [settings](mockups/index.html#settings) |

## Данные

| Функция | Этап | Где есть | Экран |
|---|---|---|---|
| Дерево: схемы, таблицы, представления, функции, типы, фильтр | 1A | DB, DG | [data](mockups/index.html#data) |
| Фильтр: `WHERE` и `ORDER BY` с подсветкой и подсказками столбцов, операторов и значений enum, ошибка на месте | 1B | DB, DG | [filter](mockups/index.html#filter), [filtererr](mockups/index.html#filtererr) |
| Таблица: страницы, порядок и закрепление столбцов | 1B | DB, DG | [data](mockups/index.html#data) |
| Просмотр значения: JSON, текст, двоичное; строка целиком; связанные строки | 1B | DB, DG | [value](mockups/index.html#value) |
| Экспорт и копирование: CSV, JSON, JSON Lines, SQL, XLSX, Markdown | 1B | DB, DG | [exporting](mockups/index.html#exporting) |
| Правка, вставка, удаление, обзор SQL перед отправкой | 1C | DB, DG | [edit](mockups/index.html#edit), [review](mockups/index.html#review) |
| Редактор ячейки у самой ячейки: подсветка, форматирование, NULL | 1C | DB, DG | [cell](mockups/index.html#cell) |
| Редактор ячейки в диалоге: JSON, XML, HTML, SQL, Markdown, двоичное; формат, сжатие, поиск, проверка, сравнение, файл | 1C | DB, DG | [celldlg](mockups/index.html#celldlg), [text](mockups/index.html#text) |
| Строку изменил кто-то ещё | 1C | | [conflict](mockups/index.html#conflict) |
| Таблица без ключа | 1C | DB | [nokey](mockups/index.html#nokey) |
| Импорт CSV, JSON, JSON Lines: сопоставление столбцов и вложенных путей, upsert, ошибки | 2 | DB | [importing](mockups/index.html#importing), [importjson](mockups/index.html#importjson) |
| Поиск значения по всем таблицам | 2 | DG | [search](mockups/index.html#search) |
| Тестовые данные | 3 | DB | |

## SQL

| Функция | Этап | Где есть | Экран |
|---|---|---|---|
| Вкладки, файлы запросов в проекте, выбор соединения и схемы | 1A | DB, DG | [query](mockups/index.html#query) |
| Скретчпад: одна вкладка на проект, сохраняется сама, у каждой команды свой результат | 1A | DB | [scratch](mockups/index.html#scratch) |
| Подсказки по схеме, псевдонимам и связям | 1A | DB, DG | [complete](mockups/index.html#complete) |
| Запуск выделенного, команды под курсором или всего файла | 1A | DB, DG | [query](mockups/index.html#query) |
| Отмена, время, ход отмены | 1A | DG | [running](mockups/index.html#running), [stopping](mockups/index.html#stopping) |
| Лимит строк, продолжение, закрытый результат | 1A | DB, DG | [limit](mockups/index.html#limit), [expired](mockups/index.html#expired) |
| Ошибка на месте в тексте | 1A | DB, DG | [error](mockups/index.html#error) |
| Исправление под ошибкой: ближайшее имя таблицы, тот же SQL на соединении с правом записи; ничего не запускается само | 1A | | [error](mockups/index.html#error), [readonly](mockups/index.html#readonly) |
| Результат текстом, сообщения сервера | 1A | DB, DG | [query](mockups/index.html#query) |
| Палитра: команды, таблицы, запросы, история | 1A | | [palette](mockups/index.html#palette) |
| Переход к таблице или запросу отдельно от команд, запрос находится и по тексту | 1A | DG | [settings](mockups/index.html#settings) |
| История | 1B | | [history](mockups/index.html#history) |
| Форматирование, параметры запроса, сниппеты | 2 | DB | |
| План запроса, с выполнением и без: дерево, граф, flame, текст; время, промах оценки, буферы, сравнение с прошлым | 2 | DB, DG | [plan](mockups/index.html#plan), [plangraph](mockups/index.html#plangraph), [planflame](mockups/index.html#planflame), [plantext](mockups/index.html#plantext) |
| График результата | 3 | DB, DG | [chart](mockups/index.html#chart) |

## Схема и сервер

| Функция | Этап | Где есть | Экран |
|---|---|---|---|
| Столбцы, индексы, внешние ключи, DDL до применения | 2 | DB, DG | [structure](mockups/index.html#structure) |
| SQL таблицы или представления в её вкладке | 2 | DB, DG | [structure](mockups/index.html#structure) |
| Применилось не всё | 2 | | [ddl](mockups/index.html#ddl) |
| Сессии, блокировки, медленные запросы, размеры | 2 | DB | [activity](mockups/index.html#activity) |
| Диаграмма связей: поиск, раскладка, масштаб, картинка | 3 | DB | [diagram](mockups/index.html#diagram) |
| Визуальный билдер: таблицы, столбцы и связи на диаграмме, результат сразу виден как SQL | 3 | DB | [builder](mockups/index.html#builder) |
| Сравнение схем и миграция: источник и цель, потери видны, удаления не отмечены | 3 | DB | [compare](mockups/index.html#compare) |
| Сравнение данных | 3 | DB, DG | [compare](mockups/index.html#compare) |
| Dump и restore установленными программами, проверка версий | 3 | DB | [dump](mockups/index.html#dump) |

## Ассистент

| Функция | Этап | Где есть | Экран |
|---|---|---|---|
| Чат рядом с запросом, инструменты: схема, чтение, план | 2 | DB, DG | [agent](mockups/index.html#agent) |
| Доступ: ничего, схема, схема и строки | 2 | DG | [access](mockups/index.html#access) |
| Предложенный SQL: открыть или выполнить самому | 2 | | [agent](mockups/index.html#agent) |
| Объяснить ошибку и план | 2 | DB, DG | [error](mockups/index.html#error), [plan](mockups/index.html#plan) |
| `unidb mcp` для внешних агентов с отдельным разрешением | 2 | DG | |

## Программа

| Функция | Этап | Экран |
|---|---|---|
| Светлая и тёмная тема | 1A | все |
| Вкладки и раскладка после перезапуска, без повтора SQL | 1B | |
| Проверка новой версии, выключается | 1B | [settings](mockups/index.html#settings) |
| Настройки: общие, вид, редактор, таблицы, запросы, ассистент, клавиши, пароли; для себя и для проекта | 1B | [settings](mockups/index.html#settings) |

## Другие клиенты на GPUI

По README на 2026-12-28.

| Клиент | Базы | Заметно |
|---|---|---|
| [DBFlux](https://github.com/0xErwin1/dbflux) | Больше 15, в том числе все три наши | Самый зрелый: 2 043 коммита, 688 звёзд. Туннели, MCP с подтверждением записи |
| [dbdelve](https://github.com/ShayanAbbas1/dbdelve) | Все три и ещё четыре | Режимы read-only, туннель через системный `ssh`, импорт из DBeaver |
| [Ace](https://github.com/imaben/Ace) | Все три, KingbaseES | Пароли в `credentials.json`, нет переподключения |
| [tables](https://github.com/wess/tables) | Все три | Правки копятся и видны как SQL, диаграмма, сравнение схем |
| [pgui](https://github.com/duanebester/pgui) | PostgreSQL, MySQL | Туннель, keyring, ассистент только на Anthropic |

Ни один из этих README не описывает отмену обычного SQL-запроса, конфликт правок и обрыв во время commit.

## Источники

- DataGrip: [2026.1](https://www.jetbrains.com/datagrip/whatsnew/2026-1/), [данные](https://www.jetbrains.com/help/datagrip/data-editor-and-viewer.html), [SSH и SSL](https://www.jetbrains.com/help/datagrip/configuring-ssh-and-ssl.html). Статья о 2026.3 не открылась (403), из неё взято только то, что показал поиск.
- DBeaver: [редакции](https://dbeaver.com/edition/), [данные](https://dbeaver.com/docs/dbeaver/Data-Editor/), [SQL](https://dbeaver.com/docs/dbeaver/SQL-Editor/), [типы соединений](https://dbeaver.com/docs/dbeaver/Connection-Types/), [SSH](https://dbeaver.com/docs/dbeaver/SSH-Configuration/), [AI](https://dbeaver.com/docs/dbeaver/AI-Smart-Assistance/). Сравнение схем и данных, тестовые данные и dump там только в платных редакциях.
