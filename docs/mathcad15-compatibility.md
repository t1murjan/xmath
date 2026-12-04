# Совместимость XMath с Mathcad 15

Проверенный коммит XMath — `5c730cc`. Полного совпадения с классическим PTC Mathcad 15 нет. Основные сценарии расчёта работают, но некоторые выражения дают другой результат, а при переносе листов `.xmcd` часть областей теряет свойства и возможность редактирования.

## Расчёты и рабочие листы

| Область | Что работает в XMath | Где расходится с Mathcad 15 |
| --- | --- | --- |
| Формулы, массивы и диапазоны | Локальные и глобальные определения, функции, `ORIGIN`, индексированные определения, матричные операции и векторизация | Неопределённые `i` и `j` трактуются как мнимая единица. Руководство Mathcad 15 требует `1i` или `1j`. [`eval.rs`](../crates/xmath-core/src/eval.rs#L411), [User’s Guide, гл. 4](https://pdfcoffee.com/mathcad-users-guide-pdf-free.html) |
| Единицы | Расчёты с размерностями, единицы вывода, температуры, SI, MKS, CGS и U.S. | XMath проверяет размерность выбранной при вызове ветки. В Mathcad 15 проверка статическая, а размерность результата функции не может зависеть от числового значения аргумента. Список систем XMath ограничен четырьмя встроенными вариантами. [`format.rs`](../crates/xmath-core/src/format.rs#L123), [PTC Migration Guide, стр. 27–28](https://www.ptc.com/support/-/media/support/refdocs/Mathcad_Prime/12_0/migration_guide.pdf#page=27) |
| Численные методы и блоки решения | Интегралы, производные, `root`, `polyroots`, `lsolve`, `Given` с `Find`, `Minerr`, `Minimize` и `Maximize`, `rkfixed` и `Rkadapt` | `root` использует внутренние допуски, а в Mathcad 15 его точность зависит от `TOL`. В XMath отсутствуют `Odesolve` и `pdesolve`, а алгоритмы и выбор веток блока решения отличаются. [`eval.rs`](../crates/xmath-core/src/eval.rs#L1476), [`solve.rs`](../crates/xmath-core/src/solve.rs#L20), [User’s Guide, гл. 9](https://pdfcoffee.com/mathcad-users-guide-pdf-free.html), [PTC M050 Read This First](https://community.ptc.com/sejnu66972/attachments/sejnu66972/PTCMathcad/217830/1/MC15M050_Readme.pdf#page=7) |
| Программы | Локальные присваивания и функции, циклы, условия, `return`, `break`, `continue` и `on error`. Тесты покрывают импорт этих конструкций из `.xmcd` | Есть ограничение числа итераций и другое поведение при определении размерности результата. Отладчик программ Mathcad 15 отсутствует. [`xmcd_programs.rs`](../crates/xmath-core/tests/xmcd_programs.rs), [сравнение функций PTC, стр. 4](https://ptc-p-001.sitecorecontenthub.cloud/api/public/content/fc60d174eef344709286cbed261d90b0?v=604e543c#page=4) |
| Символьные вычисления | Стрелка `→`, в том числе `simplify`, `expand`, `factor`, `solve`, `series`, `assume` и `substitute`. Верхнеуровневые области `symEval` импортируются | Нет `laplace` и `invlaplace`. Команды меню «Символика» отключены. Для квадратной матрицы `M^0 →` возвращает скаляр `1`, а численное `M^0 =` возвращает единичную матрицу. [`symbolic/mod.rs`](../crates/xmath-core/src/symbolic/mod.rs#L218), [`xmcd.rs`](../crates/xmath-core/src/xmcd.rs#L585), [User’s Guide, гл. 13](https://pdfcoffee.com/mathcad-users-guide-pdf-free.html), [PTC M050 Read This First](https://community.ptc.com/sejnu66972/attachments/sejnu66972/PTCMathcad/217830/1/MC15M050_Readme.pdf#page=8) |
| Встроенные функции и данные | Линейная алгебра, статистика, распределения, интерполяция, регрессия, БПФ, часть функций обработки сигналов и изображений. Чтение PRN, CSV и Excel, запись PRN и CSV | В числе отсутствующих функций `Anova`, `polyfitc`, `statespace` и `WRITEEXCEL`. Пакеты функций Mathcad покрыты частично. Data Table и Input Table из `.xmcd` преобразуются в матрицы. [`builtins.rs`](../crates/xmath-core/src/builtins.rs#L9), [`fileio.rs`](../crates/xmath-core/src/fileio.rs#L87), [PTC M050 Read This First](https://community.ptc.com/sejnu66972/attachments/sejnu66972/PTCMathcad/217830/1/MC15M050_Readme.pdf) |
| Графики | X-Y, полярные, поверхности, контуры, 3D-точки и 3D-гистограммы | При экспорте в `.xmcd` X-Y передаётся как график, с ограничениями на перенос стилей и параметров осей. Для поверхностей, контуров, точек и объёмных столбцов XMath пишет 3D-компонент Mathcad с полем данных. Графики Mathcad с несколькими трассами XMath сохраняет в исходном виде. Полярный график переносится как картинка с данными XMath в комментарии. У XMath нет анимации, 3D-векторного поля и графика из участков поверхности. [`xmcd_export.rs`](../crates/xmath-core/src/xmcd_export.rs#L292), [`plot3d.rs`](../crates/xmath-core/src/plot3d.rs#L11), [сравнение функций PTC, стр. 4–5](https://ptc-p-001.sitecorecontenthub.cloud/api/public/content/fc60d174eef344709286cbed261d90b0?v=604e543c#page=4) |
| Форматирование, печать и обмен | Области с формулами, текстом и рисунками, ссылки на листы, печать, PDF, импорт и экспорт `.xmcd` | Сжатый `.xmcdz`, бинарный `.mcd`, шаблоны Mathcad и электронные книги не поддерживаются как форматы продукта. Вложенное содержимое закрытых областей разворачивается, ручные разрывы страниц пропускаются, часть оформления теряется. Поиск, замена и проверка орфографии отключены. [`xmcd.rs`](../crates/xmath-core/src/xmcd.rs#L343), [`app.rs`](../crates/xmath-gui/src/app.rs#L1788), [User’s Guide, гл. 6–7](https://pdfcoffee.com/mathcad-users-guide-pdf-free.html) |
| Интеграции | Ссылки на рабочие листы и собственное управление через CLI и MCP | Компоненты Excel и OLE, скриптовые элементы управления, пользовательские DLL и Automation API Mathcad не выполняются. Для некоторых объектов импорт использует сохранённое изображение. [`xmcd.rs`](../crates/xmath-core/src/xmcd.rs#L429), [сравнение функций PTC, стр. 5](https://ptc-p-001.sitecorecontenthub.cloud/api/public/content/fc60d174eef344709286cbed261d90b0?v=604e543c#page=5) |

## Воспроизведение

Каждый блок можно сохранить как `.txt` и открыть через `xmath-cli`. XMath вычисляет обе ветки, а описанная PTC проверка размерностей Mathcad 15 запрещает такое определение функции. [PTC Migration Guide, стр. 27–28](https://www.ptc.com/support/-/media/support/refdocs/Mathcad_Prime/12_0/migration_guide.pdf#page=27)

```text
f(x) := { if x > 0 { 1 m } otherwise { 1 s } }
f(1) =
f(-1) =
```

Численное возведение матрицы в нулевую степень даёт единичную матрицу, символьное даёт скаляр. Преобразования Лапласа завершаются сообщением о неизвестном ключевом слове.

```text
M := [1, 2; 3, 4]
M^0 =
M^0 ->
exp(-t) -> laplace, t, s
1/(s+1) -> invlaplace, s, t
```

При экспорте `examples/plots.xmath` команда создала три области `<plot>` для X-Y, четыре области `<component>` для 3D и одну область `<picture>` для полярного графика. PDF из того же листа открылся как документ на две страницы.

```sh
xmath-cli examples/plots.xmath --export-xmcd /tmp/xmath-plots.xmcd --pdf /tmp/xmath-plots.pdf
```

## Достоверность сравнения

- `cargo test --locked --offline --workspace` — 309 тестов прошли, 6 помечены `#[ignore]`. Все восемь листов `examples/*.xmath` вычислились через CLI без ошибок.
- Предыдущий прогон на 704 листах дал 1387 `OK`, 96 `MISMATCH`, 546 `NOT EVALUATED` и 133 `SKIPPED` по областям с результатами. Эти числа взяты из документации проекта. Закрытый корпус и работающая установка Mathcad 15 в текущем окружении отсутствуют. [Данные предыдущего прогона](xmcd-import.md#проверка-совместимости-xmath-cli---check)
- Дополнительно проверены сохранённые результаты листов с метаданными `Mathcad Professional 14.1`, в учебных примерах и расчётах PFC. При лимите 12 секунд на файл шесть из десяти листов завершились. `--check` показал 139 `OK`, 10 `MISMATCH` и 44 `NOT EVALUATED`. Это отдельная выборка классического формата. Один из её примеров подтвердил расхождение для `M^0 →`. [Учебные листы](https://github.com/Tut-Turuu/mathcad/tree/699446c), [расчёты PFC](https://github.com/yunhongc3-crypt/Mathcad/tree/109f77d)
- У самого `--check` два подтверждённых дефекта. Лист с `READPRN("local.prn")` открывает файл рядом с листом при обычном запуске CLI, а `--check /путь/лист.xmcd` ищет его в рабочем каталоге процесса. В синтетическом `.xmcd` с `exp(1000)` и сохранённым конечным числом `5` проверка выдаёт `OK` при фактическом результате `∞`. В этом случае обе стороны сравнения `разница ≤ допуск` становятся бесконечностью. [`xmcd_check.rs`](../crates/xmath-core/src/xmcd_check.rs#L74), [`close`](../crates/xmath-core/src/xmcd_check.rs#L336)

README отмечает символьные вычисления как запланированные, хотя стрелка `→` работает. В таблице ограничений импорта также устарели строки про удаление векторизации и замену всех символьных вычислений численными. Оба оператора имеют реализованные пути импорта, а результат зависит от поддерживаемого выражения и ключевого слова. [`README.md`](../README.md#что-уже-работает-а-что-в-разработке), [`xmcd.rs`](../crates/xmath-core/src/xmcd.rs#L585), [`xmcd.rs`](../crates/xmath-core/src/xmcd.rs#L834)
