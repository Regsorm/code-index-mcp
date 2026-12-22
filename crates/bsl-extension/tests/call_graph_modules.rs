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
            &|file, caller, callee| {
                let (path, name) = bsl
                    .bound_callees(storage, &path_of(file), caller)
                    .remove(callee)?;
                Some((name, path))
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
