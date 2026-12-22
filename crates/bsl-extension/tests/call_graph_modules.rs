//! Вызовы одноимённых модулей и процедур: от файлов на диске до графа вызовов
//! (#150).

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
