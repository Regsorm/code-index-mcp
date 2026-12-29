//! Вызовы одноимённых модулей и процедур: от файлов на диске до графа вызовов
//! и дерева `get_call_tree` (#150, #151).

use bsl_extension::{
    index_extras::run_index_extras, schema::SCHEMA_EXTENSIONS, BslLanguageProcessor,
};
use code_index_core::extension::LanguageProcessor;
use code_index_core::indexer::Indexer;
use code_index_core::storage::Storage;
use tempfile::TempDir;

fn index(files: &[(&str, &str)]) -> (TempDir, Storage) {
    let tmp = TempDir::new().unwrap();
    for (path, body) in files {
        let path = tmp.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
    let mut storage = Storage::open_in_memory().unwrap();
    storage.apply_schema_extensions(SCHEMA_EXTENSIONS).unwrap();
    Indexer::new(&mut storage)
        .full_reindex(tmp.path(), false)
        .unwrap();
    run_index_extras(tmp.path(), &mut storage).unwrap();
    (tmp, storage)
}

fn callers(storage: &Storage, name: &str, module: &str) -> Vec<String> {
    let mut found: Vec<String> = BslLanguageProcessor::new()
        .resolved_callers(storage, name, &|path| path.contains(module))
        .unwrap()
        .into_iter()
        .map(|call| call.caller)
        .collect();
    found.sort();
    found
}

const FACTORY: (&str, &str) = (
    "base/CommonModules/ОбщегоНазначения/Ext/Module.bsl",
    "Функция ОбщийМодуль(Имя) Экспорт\n\tВозврат Вычислить(Имя);\nКонецФункции\n",
);
const TARGET: (&str, &str) = (
    "base/CommonModules/Цель/Ext/Module.bsl",
    "Процедура Записать() Экспорт\nКонецПроцедуры\n",
);
const CONSUMER: (&str, &str) = (
    "base/CommonModules/Потребитель/Ext/Module.bsl",
    "Процедура ЧерезПеременную() Экспорт\n\tМодуль = ОбщегоНазначения.ОбщийМодуль(\"Цель\");\n\tМодуль.Записать();\nКонецПроцедуры\n\nПроцедура Напрямую() Экспорт\n\tЦель.Записать();\nКонецПроцедуры\n",
);

/// #150: код расширения в общем модуле не отнимает адрес у вызовов методов основы.
#[test]
fn extension_code_keeps_calls_through_variable() {
    let extension = |body| {
        (
            "extensions/Доработка/CommonModules/Цель/Ext/Module.bsl",
            body,
        )
    };
    let both = ["Напрямую", "ЧерезПеременную"];
    let (_tmp, storage) = index(&[FACTORY, TARGET, CONSUMER]);
    assert_eq!(
        callers(&storage, "Записать", "base/CommonModules/Цель/"),
        both
    );

    let own = extension("Процедура д_Своя() Экспорт\nКонецПроцедуры\n");
    let (_tmp, storage) = index(&[FACTORY, TARGET, CONSUMER, own]);
    assert_eq!(
        callers(&storage, "Записать", "base/CommonModules/Цель/"),
        both
    );

    // Метод экспортируют обе копии: какую вызывают, неизвестно, адреса нет.
    let same = extension("Процедура Записать() Экспорт\nКонецПроцедуры\n");
    let (_tmp, storage) = index(&[FACTORY, TARGET, CONSUMER, same]);
    assert!(callers(&storage, "Записать", "CommonModules/Цель/").is_empty());
}

/// Рёбра дерева: `(глубина, вызывающая, вызываемая, модуль вызова)`.
fn tree(storage: &Storage, root: &str, down: bool) -> Vec<(i64, String, String, String)> {
    let bsl = BslLanguageProcessor::new();
    let path_of = |id| storage.get_path_by_file_id(id).unwrap().unwrap();
    let (edges, _) = storage
        .call_tree_walk(
            root,
            down,
            5,
            100,
            &|name, file| match file {
                Some(id) => bsl.callers_of_definition(storage, name, &path_of(id)),
                None => bsl.qualified_callers(storage, name),
            },
            &|file, caller, callee, line| {
                bsl.bound_callees(storage, &path_of(file), caller)
                    .at(callee, line)
            },
        )
        .unwrap();
    edges
        .into_iter()
        .map(|e| {
            let path = e.path.unwrap();
            let module = path.split("CommonModules/").nth(1).unwrap();
            let module = module.split('/').next().unwrap().to_string();
            (e.depth, e.caller, e.callee, module)
        })
        .collect()
}

fn edges(expected: &[(i64, &str, &str, &str)]) -> Vec<(i64, String, String, String)> {
    expected
        .iter()
        .map(|(d, a, b, m)| (*d, a.to_string(), b.to_string(), m.to_string()))
        .collect()
}

/// #151: дальше корня дерево идёт по модулю процедуры, а не по её имени.
#[test]
fn call_tree_does_not_follow_namesakes() {
    let (_tmp, storage) = index(&[
        (
            "CommonModules/Start/Ext/Module.bsl",
            "Procedure Main() Export\n\n\tGoods.Fill();\n\nEndProcedure\n",
        ),
        (
            "CommonModules/Goods/Ext/Module.bsl",
            "Procedure Fill() Export\n\n\tPrices.Load();\n\nEndProcedure\n",
        ),
        (
            "CommonModules/Prices/Ext/Module.bsl",
            "Procedure Load() Export\n\n\tPricesEnd();\n\nEndProcedure\n\nProcedure PricesEnd()\nEndProcedure\n",
        ),
        (
            "CommonModules/Namesake/Ext/Module.bsl",
            "Procedure Fill() Export\n\n\tForeign.Step();\n\nEndProcedure\n\nProcedure Load() Export\n\n\tForeign.Step();\n\nEndProcedure\n",
        ),
        (
            "CommonModules/Foreign/Ext/Module.bsl",
            "Procedure Step() Export\nEndProcedure\n",
        ),
        (
            "CommonModules/OtherStart/Ext/Module.bsl",
            "Procedure Run() Export\n\n\tNamesake.Fill();\n\nEndProcedure\n\nProcedure RunLoad() Export\n\n\tNamesake.Load();\n\nEndProcedure\n",
        ),
    ]);
    assert_eq!(
        tree(&storage, "Main", true),
        edges(&[
            (1, "Main", "Fill", "Start"),
            (2, "Fill", "Load", "Goods"),
            (3, "Load", "PricesEnd", "Prices"),
        ])
    );
    assert_eq!(
        tree(&storage, "PricesEnd", false),
        edges(&[
            (1, "Load", "PricesEnd", "Prices"),
            (2, "Fill", "Load", "Goods"),
            (3, "Main", "Fill", "Start"),
        ])
    );
}

/// Вызов без адреса (метод есть и в основе, и в расширении) из дерева вверх не
/// пропадает, а вызовы одноимённого метода другого модуля в него не попадают.
#[test]
fn call_tree_up_keeps_calls_without_address() {
    let (_tmp, storage) = index(&[
        (
            TARGET.0,
            "Процедура Записать() Экспорт\n\tШаг();\nКонецПроцедуры\n\nПроцедура Шаг()\nКонецПроцедуры\n",
        ),
        (
            "extensions/Доработка/CommonModules/Цель/Ext/Module.bsl",
            "Процедура Записать() Экспорт\nКонецПроцедуры\n",
        ),
        (
            "base/CommonModules/Чужой/Ext/Module.bsl",
            "Процедура Записать() Экспорт\nКонецПроцедуры\n",
        ),
        (
            CONSUMER.0,
            "Процедура Свой() Экспорт\n\tЦель.Записать();\nКонецПроцедуры\n\nПроцедура НеСвой() Экспорт\n\tЧужой.Записать();\nКонецПроцедуры\n",
        ),
    ]);
    assert_eq!(
        tree(&storage, "Шаг", false),
        edges(&[
            (1, "Записать", "Шаг", "Цель"),
            (2, "Свой", "Записать", "Потребитель"),
        ])
    );
}

/// Дерево проходит из расширения в модуль основы: через вызов процедуры по имени
/// и через `ПродолжитьВызов` (#152), в обе стороны.
#[test]
fn call_tree_passes_from_extension_to_base() {
    let xml = |root: &str, name: &str| {
        (
            format!("{root}/CommonModules/{name}.xml"),
            format!("<MetaDataObject><CommonModule uuid=\"{root}-{name}\"><Properties><Name>{name}</Name></Properties></CommonModule></MetaDataObject>"),
        )
    };
    let configuration = |root: &str| {
        (
            format!("{root}/Configuration.xml"),
            "<MetaDataObject><Configuration><ChildObjects><CommonModule>Цель</CommonModule></ChildObjects></Configuration></MetaDataObject>".to_string(),
        )
    };
    let extension = "extensions/Доработка";
    let mut files = vec![
        configuration("base"),
        configuration(extension),
        xml("base", "Цель"),
        xml(extension, "Цель"),
        (
            TARGET.0.to_string(),
            "Процедура Записать() Экспорт\n\tШаг();\nКонецПроцедуры\n\nПроцедура Шаг()\n\tКонецШага();\nКонецПроцедуры\n\nПроцедура КонецШага()\nКонецПроцедуры\n".to_string(),
        ),
    ];
    files.push((
        format!("{extension}/CommonModules/Цель/Ext/Module.bsl"),
        "&Вместо(\"Записать\")\nПроцедура д_Записать()\n\tПродолжитьВызов();\nКонецПроцедуры\n\nПроцедура д_Прямо()\n\tШаг();\nКонецПроцедуры\n".to_string(),
    ));
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();
    let (_tmp, storage) = index(&files);
    assert_eq!(
        tree(&storage, "д_Записать", true),
        edges(&[
            (1, "д_Записать", "Записать", "Цель"),
            (2, "Записать", "Шаг", "Цель"),
            (3, "Шаг", "КонецШага", "Цель"),
        ])
    );
    assert_eq!(
        tree(&storage, "д_Прямо", true),
        edges(&[
            (1, "д_Прямо", "Шаг", "Цель"),
            (2, "Шаг", "КонецШага", "Цель"),
        ])
    );
    let up = tree(&storage, "КонецШага", false);
    for (depth, caller) in [
        (1, "Шаг"),
        (2, "Записать"),
        (2, "д_Прямо"),
        (3, "д_Записать"),
    ] {
        assert!(
            up.iter().any(|e| e.0 == depth && e.1 == caller),
            "{caller}: {up:?}"
        );
    }
}

/// Одна переменная — разные модули. Каждый вызов ведёт в свой модуль: вызывающие,
/// вызываемые и дерево называют ту строку, на которой вызван именно он.
#[test]
fn one_variable_holds_different_modules() {
    let module = |name: &str| format!("base/CommonModules/{name}/Ext/Module.bsl");
    let (first, second) = (module("Первый"), module("Второй"));
    let body = "Процедура Записать() Экспорт\nКонецПроцедуры\n";
    let caller = "// шапка\n\nПроцедура Подряд() Экспорт\n\tМ = ОбщегоНазначения.ОбщийМодуль(\"Первый\");\n\tМ.Записать();\n\
        \tМ = ОбщегоНазначения.ОбщийМодуль(\"Второй\");\n\tМ.\n\t\tЗаписать();\n\tМ = Прочее();\n\tМ.Записать();\nКонецПроцедуры\n\n\
        Процедура Ветки(А) Экспорт\n\tЕсли А Тогда\n\t\tМ = ОбщегоНазначения.ОбщийМодуль(\"Первый\");\n\tИначе\n\
        \t\tМ = ОбщегоНазначения.ОбщийМодуль(\"Второй\");\n\tКонецЕсли;\n\tМ.Записать();\nКонецПроцедуры\n";
    let (_tmp, storage) = index(&[
        FACTORY,
        (&first, body),
        (&second, body),
        (CONSUMER.0, caller),
    ]);
    let bsl = BslLanguageProcessor::new();
    let lines = |path: &str| -> Vec<(String, usize)> {
        let resolved = bsl.resolved_callers(&storage, "Записать", &|p| p == path);
        let mut found: Vec<_> = resolved
            .unwrap()
            .into_iter()
            .map(|c| (c.caller, c.line))
            .collect();
        found.sort();
        let mut same: Vec<_> = bsl
            .callers_of_definition(&storage, "Записать", path)
            .into_iter()
            .map(|c| (c.caller, c.line))
            .collect();
        same.sort();
        assert_eq!(found, same, "{path}");
        found
    };
    let place = |caller: &str, line| (caller.to_string(), line);
    assert_eq!(lines(&first), [place("Ветки", 19), place("Подряд", 5)]);
    assert_eq!(lines(&second), [place("Ветки", 19), place("Подряд", 8)]);
    let all = bsl.qualified_callers(&storage, "Записать");
    assert_eq!(all.len(), 3, "вызов у неизвестного объекта не наш: {all:?}");

    let to = |path: &str| ("Записать".to_string(), path.to_string());
    let bound = bsl.bound_callees(&storage, CONSUMER.0, "Подряд");
    assert_eq!(bound.at("М.Записать", 5), [to(&first)]);
    assert_eq!(bound.at("М.Записать", 8), [to(&second)]);
    assert!(bound.at("М.Записать", 10).is_empty());
    let bound = bsl.bound_callees(&storage, CONSUMER.0, "Ветки");
    assert_eq!(bound.at("М.Записать", 19), [to(&second), to(&first)]);

    let down: Vec<_> = tree(&storage, "Ветки", true)
        .into_iter()
        .filter(|e| e.2 == "Записать")
        .collect();
    assert_eq!(down.len(), 2, "по ребру на модуль: {down:?}");
}

/// Параметр или переменная модуля с именем общего модуля закрывает его: вызов через
/// такое имя — не вызов модуля.
#[test]
fn shadowed_module_name_is_not_a_module_call() {
    let caller = "Перем Другая;\n\nПроцедура СвойПараметр(Знач цель = Неопределено, Б) Экспорт\n\tЦель.Записать();\n\tЦЕЛЬ.Записать();\n\tДругая.Записать();\nКонецПроцедуры\n\n\
        Процедура Настоящий(Б) Экспорт\n\tцель.Записать();\nКонецПроцедуры\n";
    let other = "base/CommonModules/Другая/Ext/Module.bsl";
    let (_tmp, storage) = index(&[
        TARGET,
        (other, TARGET.1),
        ("base/Catalogs/Склады/Ext/ObjectModule.bsl", caller),
    ]);
    assert_eq!(
        callers(&storage, "Записать", "CommonModules/Цель/"),
        ["Настоящий"]
    );
    assert!(callers(&storage, "Записать", "CommonModules/Другая/").is_empty());
    let bsl = BslLanguageProcessor::new();
    let all: Vec<String> = bsl
        .qualified_callers(&storage, "Записать")
        .into_iter()
        .map(|c| c.caller)
        .collect();
    assert_eq!(all, ["Настоящий"]);

    // Метод есть и в копии расширения: адреса у вызова нет, отбор тот же.
    let copy = "extensions/Доработка/CommonModules/Цель/Ext/Module.bsl";
    let (_tmp, storage) = index(&[
        TARGET,
        (copy, TARGET.1),
        ("base/Catalogs/Склады/Ext/ObjectModule.bsl", caller),
    ]);
    let found: Vec<String> = bsl
        .callers_of_definition(&storage, "Записать", TARGET.0)
        .into_iter()
        .map(|c| c.caller)
        .collect();
    assert_eq!(found, ["Настоящий"]);
}

/// Без имени модуля вызываются процедуры глобального общего модуля и, из формы,
/// модуля своего объекта. Тёзка в чужом модуле адресом не становится: обычно
/// это функция платформы. Смена признака `Global` меняет адреса без правки кода.
#[test]
fn bare_call_reaches_only_procedures_visible_without_module_name() {
    let common = |global: bool| {
        format!(
            "<MetaDataObject><CommonModule uuid=\"1\"><Properties><Name>Общий</Name>\
             <Global>{global}</Global></Properties></CommonModule></MetaDataObject>"
        )
    };
    let edt = |global: bool| {
        let flag = if global { "<global>true</global>" } else { "" };
        format!("<mdclass:CommonModule uuid=\"1\"><name>Общий</name>{flag}</mdclass:CommonModule>")
    };
    let export = |name: &str| format!("Функция {name}() Экспорт\nКонецФункции\n");
    let service = export("Состояние");
    let own = export("СвойМетод");
    let shared = export("Общая");
    let caller = "Процедура Вызов()\n\tСостояние();\n\tСвойМетод();\n\tОБЩАЯ();\nКонецПроцедуры\n";
    let root = "base/CommonModules/Общий";
    for (module, descriptor, text) in [
        (
            format!("{root}/Ext/Module.bsl"),
            format!("{root}.xml"),
            &common as &dyn Fn(bool) -> String,
        ),
        (
            format!("{root}/Module.bsl"),
            format!("{root}/Общий.mdo"),
            &edt,
        ),
    ] {
        let form = "External/О/Form/Ф/Form.obj.bsl";
        let object = "External/О/ExternalDataProcessor.obj.bsl";
        let other = "base/Catalogs/Т/Ext/ObjectModule.bsl";
        let files = |global: bool| {
            index(&[
                ("base/HTTPServices/С/Ext/Module.bsl", &service),
                (object, &own),
                (&module, &shared),
                (&descriptor, &text(global)),
                (form, caller),
                (other, caller),
            ])
        };
        let graph = |storage: &Storage| -> Vec<(String, String, Option<String>)> {
            let conn = storage.conn();
            let mut rows = conn
                .prepare(
                    "SELECT caller_proc_key, callee_proc_name, callee_proc_key \
                     FROM proc_call_graph WHERE call_type = 'direct' ORDER BY 1, 2",
                )
                .unwrap();
            let rows = rows.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)));
            rows.unwrap().map(Result::unwrap).collect()
        };
        for start in [false, true] {
            let (tmp, mut storage) = files(start);
            for global in [start, !start] {
                if global != start {
                    let path = tmp.path().join(&descriptor);
                    std::fs::write(&path, text(global)).unwrap();
                    BslLanguageProcessor::new()
                        .index_extras_for_files(tmp.path(), &mut storage, &[path], &[])
                        .unwrap();
                    assert_eq!(graph(&storage), graph(&files(global).1), "{descriptor}");
                }
                assert!(callers(&storage, "Состояние", "HTTPServices/").is_empty());
                assert_eq!(callers(&storage, "СвойМетод", object), ["Вызов"]);
                let found = callers(&storage, "Общая", root).len();
                assert_eq!(found, if global { 2 } else { 0 }, "{descriptor}: {global}");
            }
        }
    }
}

/// Модуль в переменной проходит через местную проверку, структуру, `Вычислить("Имя")`
/// и местную функцию. Вызов, перед которым переменную подменили, адреса не имеет,
/// и ответ о нём говорит.
#[test]
fn module_variable_survives_harmless_uses_and_names_the_rest() {
    let get = "ОбщегоНазначения.ОбщийМодуль(\"Цель\")";
    let bodies = [
        (
            "Проверка",
            format!("М = {get};\n\tЕсли ЭтоМодуль(М) Тогда\n\t\tМ.Записать();\n\tКонецЕсли;"),
        ),
        (
            "Структура",
            format!("М = {get};\n\tПараметры.Вставить(\"М\", М);\n\tМ.Записать();"),
        ),
        (
            "Вычисление",
            "М = Вычислить(\"Цель\");\n\tМ.Записать();".to_owned(),
        ),
        (
            "Фабрика",
            "О = Вычислить(\"ОбщегоНазначения\");\n\tМ = О.ОбщийМодуль(\"Цель\");\n\tМ.Записать();"
                .to_owned(),
        ),
        (
            "ЧерезФункцию",
            "О = МодульБСП();\n\tМ = О.ОбщийМодуль(\"Цель\");\n\tМ.Записать();".to_owned(),
        ),
        (
            "Подмена",
            format!("М = {get};\n\tПодменить(М);\n\tМ.Записать();"),
        ),
    ];
    let mut code = String::from(
        "Функция ЭтоМодуль(Модуль)\n\tВозврат ТипЗнч(Модуль) = Тип(\"ОбщийМодуль\");\nКонецФункции\n\
         Функция МодульБСП()\n\tВозврат Вычислить(\"ОбщегоНазначения\");\nКонецФункции\n\
         Процедура Подменить(Модуль)\n\tМодуль = Неопределено;\nКонецПроцедуры\n",
    );
    for (name, body) in &bodies {
        code += &format!("Процедура {name}() Экспорт\n\t{body}\nКонецПроцедуры\n");
    }
    let (_tmp, storage) = index(&[FACTORY, TARGET, (CONSUMER.0, &code)]);
    assert_eq!(
        callers(&storage, "Записать", "CommonModules/Цель/"),
        [
            "Вычисление",
            "Проверка",
            "Структура",
            "Фабрика",
            "ЧерезФункцию"
        ]
    );
    let hint = |path: &'static str| {
        BslLanguageProcessor::new().unproven_call_hint(&storage, "Записать", &|p| p == path)
    };
    let text = hint(TARGET.0).unwrap();
    assert!(
        text.contains(", 1: ") && text.contains("(Подмена)"),
        "{text}"
    );
    assert_eq!(hint(FACTORY.0), None);
}

/// Чего граф не адресовал, `get_callees` не подбирает по имени.
#[test]
fn finished_graph_leaves_no_guesses_by_name() {
    let caller = "Процедура СвойПараметр(Цель) Экспорт\n\tЦель.Записать();\nКонецПроцедуры\n\n\
        Процедура Платформа() Экспорт\n\tЗаписать();\n\tЦель.НетТакой();\nКонецПроцедуры\n";
    let closed = "<MetaDataObject><CommonModule uuid=\"1\"><Properties><Name>Цель</Name>\
                  <Global>false</Global></Properties></CommonModule></MetaDataObject>";
    let (_tmp, storage) = index(&[
        TARGET,
        ("base/CommonModules/Цель.xml", closed),
        (CONSUMER.0, caller),
    ]);
    let bound = |name| BslLanguageProcessor::new().bound_callees(&storage, CONSUMER.0, name);
    assert!(bound("СвойПараметр").is_foreign("Цель.Записать"));
    assert!(bound("Платформа").is_foreign("Записать"));
    // Модуль назван, метода в нём не нашлось: подсказка по имени не вредит.
    assert!(!bound("Платформа").is_foreign("Цель.НетТакой"));
    // Список `get_callers` собран по имени: ответ говорит, что в `Цель` не ведёт никто.
    let hint = |name, listed| {
        BslLanguageProcessor::new().unaddressed_call_hint(&storage, name, listed, &|_| true)
    };
    let text = hint("Записать", 2).unwrap();
    assert!(
        text.contains("из 2 вызывающих") && text.contains("у 0."),
        "{text}"
    );
    assert_eq!(hint("НетТакой", 1), None);
}

/// `ЭтотОбъект` и `ЭтаФорма` — свой модуль (#250), а в обычной форме `ЭтотОбъект` —
/// её объект.
#[test]
fn this_object_and_this_form_lead_to_their_own_module() {
    let object = "base/Documents/Заказ/Ext/ObjectModule.bsl";
    let form = "base/Documents/Заказ/Forms/Форма/Ext/Form/Module.bsl";
    let ordinary = "External/О/Form/Ф/Form.obj.bsl";
    let processor = "External/О/ExternalDataProcessor.obj.bsl";
    let export = |name: &str| format!("Процедура {name}() Экспорт\nКонецПроцедуры\n");
    let call = |name: &str, arg: &str, call: &str| {
        format!("Процедура {name}({arg})\n\t{call}();\nКонецПроцедуры\n")
    };
    let object_code = call("ПередЗаписью", "Отказ", "ЭТОТОБЪЕКТ.Рассчитать")
        + &export("Рассчитать")
        + &export("Заполнить")
        + &export("ТолькоОбъект")
        + "Процедура Личная()\nКонецПроцедуры\n"
        + &call("Мимо", "", "ЭтотОбъект.Личная");
    let form_code = call("НаСервере1", "", "ЭтотОбъект.Заполнить")
        + &call("НаСервере2", "", "ThisForm.Заполнить")
        + &call("НетВФорме", "", "ЭтотОбъект.ТолькоОбъект")
        + &call("Параметр", "ЭтотОбъект", "ЭтотОбъект.Заполнить")
        + &export("Заполнить");
    let ordinary_code = call("Кнопка", "", "ЭтотОбъект.Общая")
        + &call("Кнопка2", "", "ЭтаФорма.Общая")
        + &export("Общая");
    let managed = "External/О/Form/Управляемая/Form.obj.bsl";
    let managed_code = format!(
        "&НаКлиенте\nПроцедура Команда()\n\tЭтотОбъект.Общая();\n\t\
         О = Новый ОписаниеОповещения(\"Общая\", ЭтотОбъект);\nКонецПроцедуры\n&НаКлиенте\n{}",
        export("Общая")
    );
    let (_tmp, storage) = index(&[
        (object, &object_code),
        (form, &form_code),
        (ordinary, &ordinary_code),
        (processor, &export("Общая")),
        (managed, &managed_code),
    ]);
    // Управляемая форма внешней обработки лежит так же, но `ЭтотОбъект` в ней — форма.
    assert_eq!(callers(&storage, "Общая", managed), ["Команда"]);
    let bindings = BslLanguageProcessor::new().declarative_callers(&storage, "Общая");
    let callback = bindings
        .iter()
        .find(|b| b["kind"] == "callback_registration");
    assert_eq!(callback.unwrap()["callee_path"], managed);
    assert_eq!(callers(&storage, "Рассчитать", object), ["ПередЗаписью"]);
    assert_eq!(
        callers(&storage, "Заполнить", form),
        ["НаСервере1", "НаСервере2"]
    );
    for (name, module) in [
        ("Заполнить", object),
        ("ТолькоОбъект", object),
        ("Личная", object),
    ] {
        assert!(callers(&storage, name, module).is_empty(), "{name}");
    }
    assert_eq!(callers(&storage, "Общая", processor), ["Кнопка"]);
    assert_eq!(callers(&storage, "Общая", ordinary), ["Кнопка2"]);
    // Все вызывающие доказаны — пояснять нечего.
    let hint =
        BslLanguageProcessor::new().unaddressed_call_hint(&storage, "Рассчитать", 1, &|_| true);
    assert_eq!(hint, None);
}

/// Вид формы внешней обработки называет `Form.json`, даже если директивы говорят
/// другое: управляемая форма бывает без них, а в обычной встречается лишняя.
#[test]
fn form_description_decides_what_this_object_is() {
    let code = |directive: &str| {
        format!(
            "{directive}Процедура Кнопка()\n\tЭтотОбъект.Общая();\nКонецПроцедуры\n\
             Процедура Общая() Экспорт\nКонецПроцедуры\n"
        )
    };
    let kind = |value: &str| format!("{{\n  \"name\": \"Ф\",\n  \"Тип формы\": \"{value}\"\n}}\n");
    let managed = "External/О/Form/Управляемая/Form.obj.bsl";
    let ordinary = "External/О/Form/Обычная/Form.obj.bsl";
    let processor = "External/О/ExternalDataProcessor.obj.bsl";
    let (_tmp, storage) = index(&[
        (processor, "Процедура Общая() Экспорт\nКонецПроцедуры\n"),
        (managed, &code("")),
        ("External/О/Form/Управляемая/Form.json", &kind("1")),
        (ordinary, &code("&НаКлиенте\n")),
        ("External/О/Form/Обычная/Form.json", &kind("0")),
    ]);
    let edges: Vec<(String, String)> = storage
        .conn()
        .prepare(
            "SELECT caller_proc_key, callee_proc_key FROM proc_call_graph \
             WHERE callee_proc_key IS NOT NULL ORDER BY 1",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        edges,
        [
            (format!("{ordinary}::Кнопка"), format!("{processor}::Общая")),
            (format!("{managed}::Кнопка"), format!("{managed}::Общая")),
        ]
    );
}

/// Обработчик, имя которого передали платформе строкой (#251): привязка в
/// `get_callers`, а не вызов в графе.
#[test]
fn callback_registrations_are_listed_but_not_called() {
    let form = "base/CommonForms/Ф/Ext/Form/Module.bsl";
    let other = "base/CommonForms/Другая/Ext/Form/Module.bsl";
    let client = "base/CommonModules/Клиент/Ext/Module.bsl";
    let end = "Процедура УдалитьЗавершение(Р, П) Экспорт\nКонецПроцедуры\n";
    let code = format!(
        "Процедура Удалить(К)\n\tО = Новый ОписаниеОповещения(\"удалитьЗавершение\", ЭтотОбъект);\n\t\
         О = Новый ОписаниеОповещения(\"Общее\", Клиент, , \"УдалитьЗавершение\", ЭтаФорма);\n\t\
         ПодключитьОбработчикОжидания(\"Обновить\", 1);\nКонецПроцедуры\n{end}\
         Процедура Обновить() Экспорт\nКонецПроцедуры\n\
         Процедура Поздняя()\n\tО = Новый ОписаниеОповещения(Имя, Клиент, , \"Ошибка\", Клиент);\nКонецПроцедуры\n"
    );
    let client_code = "Процедура Общее(Р, П) Экспорт\nКонецПроцедуры\n\
         Процедура Ошибка(Р, П) Экспорт\nКонецПроцедуры\n";
    let files = [(form, code.as_str()), (other, end), (client, client_code)];
    // Имена, которые стоят рядом со словом во многих телах, ищутся другим запросом.
    let noise: String = (0..80)
        .map(|n| {
            format!(
                "Процедура Шум{n}()\n\tО = Новый ОписаниеОповещения(Имя, Модуль);\n\t\
                 Имя = \"УдалитьЗавершение, Общее, Ошибка, Обновить\";\nКонецПроцедуры\n"
            )
        })
        .collect();
    let noisy = [
        &files[..],
        &[("base/CommonForms/Шум/Ext/Form/Module.bsl", &noise)],
    ]
    .concat();
    for files in [&files[..], &noisy] {
        check_callback_registrations(files, form, client);
    }
}

fn check_callback_registrations(files: &[(&str, &str)], form: &str, client: &str) {
    let (_tmp, storage) = index(files);
    let bsl = BslLanguageProcessor::new();
    let list = |name: &str| -> Vec<(String, i64, String)> {
        bsl.declarative_callers(&storage, name)
            .into_iter()
            .filter(|b| b["kind"] == "callback_registration")
            .map(|b| {
                let text = |key: &str| b[key].as_str().unwrap().to_owned();
                (
                    text("caller"),
                    b["line"].as_i64().unwrap(),
                    text("callee_path"),
                )
            })
            .collect()
    };
    let row = |line, path: &str| ("Удалить".to_owned(), line, path.to_owned());
    assert_eq!(list("УдалитьЗавершение"), [row(2, form), row(3, form)]);
    assert_eq!(list("Общее"), [row(3, client)]);
    assert_eq!(list("Обновить"), [row(4, form)]);
    let late = ("Поздняя".to_owned(), 11, client.to_owned());
    assert_eq!(list("Ошибка"), [late]);
    assert!(list("НетТакой").is_empty());
    let calls: i64 = storage
        .conn()
        .query_row(
            "SELECT count(*) FROM proc_call_graph WHERE callee_proc_key IS NOT NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(calls, 0, "граф вызовов привязки не меняют");
}
