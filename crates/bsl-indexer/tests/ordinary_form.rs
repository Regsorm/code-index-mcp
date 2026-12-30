//! Код обычной формы 1С из `Ext/Form.bin` попадает в индекс, граф и перечень форм.

use std::path::Path;
use std::process::Command;

use code_index_core::storage::Storage;

const FORM: &str = "Catalogs/Goods/Forms/List/Ext/Form.bin";

fn write(root: &Path, file: &str, bytes: &[u8]) {
    let path = root.join(file);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

fn object(kind: &str, name: &str, props: &str, children: &str) -> Vec<u8> {
    format!(
        "<MetaDataObject xmlns=\"http://v8.1c.ru/8.3/MDClasses\"><{kind} uuid=\"00000000-0000-4000-8000-0000000000{:02x}\">\
         <Properties><Name>{name}</Name>{props}</Properties><ChildObjects>{children}</ChildObjects></{kind}></MetaDataObject>",
        kind.len() + name.len()
    )
    .into_bytes()
}

/// Контейнер в раскладке Конфигуратора: оглавление и два документа.
fn form_bin(layout: &str, module: &str) -> Vec<u8> {
    let block = |data: &[u8], room: usize| {
        let mut out = format!("\r\n{:08x} {room:08x} 7fffffff \r\n", data.len()).into_bytes();
        out.extend_from_slice(data);
        out.resize(31 + room, 0);
        out
    };
    let (mut contents, mut body) = (Vec::new(), Vec::new());
    for (name, text) in [("form", layout), ("module", module)] {
        let mut header = vec![0; 20];
        header.extend(name.encode_utf16().flat_map(u16::to_le_bytes));
        header.extend([0; 4]);
        for data in [&header[..], text.as_bytes()] {
            contents.extend(((16 + 31 + 512 + body.len()) as u32).to_le_bytes());
            body.extend(block(data, data.len()));
        }
        contents.extend(0x7FFF_FFFFu32.to_le_bytes());
    }
    let mut out = vec![0xFF, 0xFF, 0xFF, 0x7F, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    out.extend(block(&contents, 512));
    out.extend(body);
    out
}

#[test]
fn code_of_an_ordinary_form_is_indexed() {
    let dir = std::env::temp_dir().join(format!("ordinary-form-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let repo = dir.join("repo");
    let listed = "<Catalog>Goods</Catalog><CommonModule>Shared</CommonModule>";
    write(
        &repo,
        "Configuration.xml",
        &object("Configuration", "Conf", "", listed),
    );
    write(
        &repo,
        "Catalogs/Goods.xml",
        &object("Catalog", "Goods", "", "<Form>List</Form>"),
    );
    let ordinary = "<FormType>Ordinary</FormType>";
    write(
        &repo,
        "Catalogs/Goods/Forms/List.xml",
        &object("Form", "List", ordinary, ""),
    );
    write(
        &repo,
        "CommonModules/Shared.xml",
        &object("CommonModule", "Shared", "", ""),
    );
    write(
        &repo,
        "CommonModules/Shared/Ext/Module.bsl",
        "Процедура Общая() Экспорт\nКонецПроцедуры\n".as_bytes(),
    );
    write(
        &repo,
        FORM,
        &form_bin(
            "{27,{70001,e1692cc2-605b-4535-84dd-28440238746c,\r\n{3,\"ПриОткрытии\",{1}}},\
             {6,d4472289-3ce7-43d3-a718-3c9c4c0d2a59,1,e1692cc2-605b-4535-84dd-28440238746c,\r\n\
             {3,\"Заполнить\",\r\n{1,\"ДействиеЗаполнить\",{1}}}}}",
            "\u{feff}// форма\r\nПроцедура ПриОткрытии()\r\n\tShared.Общая();\r\nКонецПроцедуры\r\n\
             Процедура Заполнить(Кнопка)\r\nКонецПроцедуры\r\n",
        ),
    );
    let out = Command::new(env!("CARGO_BIN_EXE_bsl-indexer"))
        .arg("index")
        .arg(&repo)
        .env("CODE_INDEX_HOME", dir.join("home"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let storage = Storage::open_file(&repo.join(".code-index/index.db")).unwrap();
    let text = |sql: &str| -> String {
        storage
            .conn()
            .query_row(sql, [], |row| row.get(0))
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
    };
    assert_eq!(
        text("SELECT fl.path || '|' || fl.language || '|' || f.name || '|' || f.line_start FROM functions f JOIN files fl ON fl.id = f.file_id WHERE fl.path LIKE '%Form.bin' AND f.name = 'ПриОткрытии'"),
        format!("{FORM}|bsl|ПриОткрытии|2")
    );
    assert_eq!(
        text("SELECT c.caller || '>' || c.callee FROM calls c JOIN files fl ON fl.id = c.file_id WHERE fl.path LIKE '%Form.bin'"),
        "ПриОткрытии>Shared.Общая"
    );
    let handlers = text("SELECT handlers_json FROM metadata_forms WHERE form_name = 'List'");
    assert!(handlers.contains("ПриОткрытии"), "{handlers}");
    // Событие формы ведёт к процедуре, а процедура — к общему модулю.
    assert_eq!(
        text("SELECT callee_proc_key FROM proc_call_graph WHERE caller_proc_key LIKE 'form::%::ПриОткрытии%'"),
        format!("{FORM}::ПриОткрытии")
    );
    // Кнопка командной панели ведёт к своей процедуре.
    assert_eq!(
        text("SELECT callee_proc_key FROM proc_call_graph WHERE caller_proc_key LIKE 'form::%::ДействиеЗаполнить%'"),
        format!("{FORM}::Заполнить")
    );
    assert_eq!(
        text(&format!("SELECT callee_proc_key FROM proc_call_graph WHERE caller_proc_key = '{FORM}::ПриОткрытии'")),
        "CommonModules/Shared/Ext/Module.bsl::Общая"
    );
    drop(storage);
    std::fs::remove_dir_all(&dir).unwrap();
}
