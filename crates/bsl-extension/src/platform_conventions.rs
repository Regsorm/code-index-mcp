//! Обработчики, которые платформа 1С вызывает по соглашению об имени.
//!
//! Самый частый случай — проведение документа: процедуру `ОбработкаПроведения`
//! не вызывает ни одна строка кода, её вызывает платформа, увидев процедуру с
//! таким именем в модуле объекта. В графе вызовов такого ребра нет и быть не
//! может — как и у подписок с событиями форм. Поэтому `get_callers` по такому
//! обработчику отвечал «вызывающих нет», и это читалось как «код мёртвый».
//!
//! Отличие от подписок и событий форм: там привязка записана в метаданных
//! (`EventSubscriptions/*.xml`, `Form.xml`), и адрес берётся оттуда. Здесь
//! записи нет вовсе — привязка держится на имени процедуры и виде модуля.
//!
//! Список сверен с синтакс-помощником платформы 8.3.24: события модулей объекта,
//! менеджера, набора записей, менеджера значения, команды и формы в русском и
//! английском вариантах. Модули приложения, сеанса и внешнего соединения сюда не
//! входят. Имя в отрыве от вида модуля ничего не значит (`ПередЗаписью` есть и в
//! модуле объекта, и в наборе записей, и в форме), поэтому решение принимается по
//! пути файла.

/// Вид модуля по пути выгрузки. `None` — вид неизвестен, соглашения не
/// применяются: у общего модуля обработчиков платформы нет.
///
/// Вид даёт имя файла — оно одно и то же в выгрузке Конфигуратора
/// (`Documents/<Имя>/Ext/ObjectModule.bsl`) и 1C:EDT (`Documents/<Имя>/ObjectModule.bsl`).
/// `Module.bsl` носят и форма, и общий модуль, и сервисы; их различает путь.
fn module_kind(rel_path: &str) -> Option<&'static str> {
    let p = rel_path.replace('\\', "/");
    let file = p.rsplit('/').next()?;
    match crate::module_constants::module_type_by_filename(file)? {
        "ObjectModule" => Some("object"),
        "ManagerModule" => Some("manager"),
        "RecordSetModule" => Some("recordset"),
        "ValueManagerModule" => Some("valuemanager"),
        // `.../Commands/<команда>/[Ext/]CommandModule.bsl`, общая команда —
        // `CommonCommands/<команда>/[Ext/]CommandModule.bsl`.
        "CommandModule" => Some("command"),
        // Модуль команды: у объекта (`.../Ext/Command/Module.bsl`) и у формы
        // (`.../Forms/<форма>/Ext/Form/Command/Module.bsl`).
        "Module"
            if p.ends_with("/Ext/Command/Module.bsl")
                || p.ends_with("/Form/Command/Module.bsl") =>
        {
            Some("command")
        }
        // Форма объекта и общая форма, в обеих раскладках.
        "Module" if crate::form_bindings::is_form_module_path(&p) => Some("form"),
        _ => None,
    }
}

/// Модуль объекта: жизненный цикл объекта и проведение документа.
const OBJECT_HANDLERS: &[(&str, &str)] = &[
    ("обработкапроведения", "проведение документа"),
    ("обработкаудаленияпроведения", "отмена проведения документа"),
    ("обработказаполнения", "заполнение нового объекта"),
    ("обработкапроверкизаполнения", "проверка заполнения"),
    ("передзаписью", "событие перед записью объекта"),
    ("призаписи", "событие записи объекта"),
    ("передудалением", "событие перед удалением"),
    ("прикопировании", "копирование объекта"),
    ("приустановкеновогономера", "установка нового номера"),
    // Те же события в английском варианте встроенного языка.
    ("posting", "проведение документа"),
    ("undoposting", "отмена проведения документа"),
    ("filling", "заполнение нового объекта"),
    ("fillcheckprocessing", "проверка заполнения"),
    ("beforewrite", "событие перед записью объекта"),
    ("onwrite", "событие записи объекта"),
    ("beforedelete", "событие перед удалением"),
    ("oncopy", "копирование объекта"),
    ("onsetnewnumber", "установка нового номера"),
    // Остальные события этого вида модуля по синтакс-помощнику платформы 8.3.24.
    (
        "обработкаинтерактивнойактивации",
        "интерактивная активизация бизнес-процесса или задачи",
    ),
    (
        "interactiveactivationprocessing",
        "интерактивная активизация бизнес-процесса или задачи",
    ),
    ("обработкапроверкивыполнения", "проверка выполнения задачи"),
    ("oncheckexecutionprocessing", "проверка выполнения задачи"),
    (
        "обработкаформированияповерсииисторииданных",
        "формирование данных по версии истории данных",
    ),
    (
        "generatefromdatahistoryversionprocessing",
        "формирование данных по версии истории данных",
    ),
    ("передвыполнением", "перед выполнением задачи"),
    ("beforeexecute", "перед выполнением задачи"),
    (
        "перединтерактивнымвыполнением",
        "перед интерактивным выполнением задачи",
    ),
    (
        "beforeexecuteinteractively",
        "перед интерактивным выполнением задачи",
    ),
    (
        "передначаломотправкиданныхглавному",
        "обмен: перед отправкой данных главному узлу",
    ),
    (
        "beforebeginsenddatatomaster",
        "обмен: перед отправкой данных главному узлу",
    ),
    (
        "передначаломотправкиданныхподчиненному",
        "обмен: перед отправкой данных подчинённому узлу",
    ),
    (
        "beforebeginsenddatatoslave",
        "обмен: перед отправкой данных подчинённому узлу",
    ),
    (
        "передсозданиемначальногообраза",
        "обмен: перед созданием начального образа",
    ),
    (
        "beforecreateinitialimage",
        "обмен: перед созданием начального образа",
    ),
    (
        "приавтоматическомсозданииновогоузла",
        "обмен: автоматическое создание нового узла",
    ),
    (
        "onautocreatenewnode",
        "обмен: автоматическое создание нового узла",
    ),
    ("привыполнении", "выполнение задачи"),
    ("onexecute", "выполнение задачи"),
    ("прикомпоновкерезультата", "формирование отчёта"),
    ("oncomposeresult", "формирование отчёта"),
    (
        "приотправкеданныхглавному",
        "обмен: отправка данных главному узлу",
    ),
    ("onsenddatatomaster", "обмен: отправка данных главному узлу"),
    (
        "приотправкеданныхподчиненному",
        "обмен: отправка данных подчинённому узлу",
    ),
    (
        "onsenddatatoslave",
        "обмен: отправка данных подчинённому узлу",
    ),
    (
        "приотправкеданныхузлаподчиненному",
        "обмен: отправка данных узла подчинённому",
    ),
    (
        "onsendnodedatatoslave",
        "обмен: отправка данных узла подчинённому",
    ),
    (
        "приполученииданныхотглавного",
        "обмен: получение данных от главного узла",
    ),
    (
        "onreceivedatafrommaster",
        "обмен: получение данных от главного узла",
    ),
    (
        "приполученииданныхотподчиненного",
        "обмен: получение данных от подчинённого узла",
    ),
    (
        "onreceivedatafromslave",
        "обмен: получение данных от подчинённого узла",
    ),
    (
        "приполученииданныхузлаотглавного",
        "обмен: получение данных узла от главного",
    ),
    (
        "onreceivenodedatafrommaster",
        "обмен: получение данных узла от главного",
    ),
    ("приустановкеновогокода", "установка нового кода"),
    ("onsetnewcode", "установка нового кода"),
];

/// Модуль менеджера: платформа обращается к нему за формой и данными выбора.
const MANAGER_HANDLERS: &[(&str, &str)] = &[
    ("обработкаполученияформы", "выбор формы объекта"),
    ("обработкаполученияданныхвыбора", "данные выбора для поля"),
    ("formgetprocessing", "выбор формы объекта"),
    ("choicedatagetprocessing", "данные выбора для поля"),
    // Остальные события этого вида модуля по синтакс-помощнику платформы 8.3.24.
    ("обработказагрузки", "загрузка из хранилища настроек"),
    ("loadprocessing", "загрузка из хранилища настроек"),
    (
        "обработкаполученияописания",
        "описание настройки в хранилище",
    ),
    ("getdescriptionprocessing", "описание настройки в хранилище"),
    (
        "обработкаполученияполейпредставления",
        "поля представления ссылки",
    ),
    (
        "presentationfieldsgetprocessing",
        "поля представления ссылки",
    ),
    ("обработкаполученияпредставления", "представление ссылки"),
    ("presentationgetprocessing", "представление ссылки"),
    (
        "обработкапослезаписиверсийисторииданных",
        "после записи версий истории данных",
    ),
    (
        "afterwritedatahistoryversionsprocessing",
        "после записи версий истории данных",
    ),
    ("обработкасохранения", "сохранение в хранилище настроек"),
    ("saveprocessing", "сохранение в хранилище настроек"),
    (
        "обработкаустановкиописания",
        "установка описания настройки в хранилище",
    ),
    (
        "setdescriptionprocessing",
        "установка описания настройки в хранилище",
    ),
];

/// Модуль набора записей регистра.
const RECORDSET_HANDLERS: &[(&str, &str)] = &[
    ("передзаписью", "событие перед записью набора"),
    ("призаписи", "событие записи набора"),
    ("обработкапроверкизаполнения", "проверка заполнения набора"),
    ("beforewrite", "событие перед записью набора"),
    ("onwrite", "событие записи набора"),
    ("fillcheckprocessing", "проверка заполнения набора"),
    // Остальные события этого вида модуля по синтакс-помощнику платформы 8.3.24.
    ("обработказаполнения", "заполнение набора"),
    ("filling", "заполнение набора"),
    (
        "обработкаформированияповерсииисторииданных",
        "формирование данных по версии истории данных",
    ),
    (
        "generatefromdatahistoryversionprocessing",
        "формирование данных по версии истории данных",
    ),
];

/// Модуль менеджера значения: он есть только у константы.
const VALUE_MANAGER_HANDLERS: &[(&str, &str)] = &[
    (
        "обработкапроверкизаполнения",
        "проверка заполнения значения константы",
    ),
    (
        "fillcheckprocessing",
        "проверка заполнения значения константы",
    ),
    (
        "обработкаформированияповерсииисторииданных",
        "формирование данных по версии истории данных",
    ),
    (
        "generatefromdatahistoryversionprocessing",
        "формирование данных по версии истории данных",
    ),
    ("передзаписью", "событие перед записью"),
    ("beforewrite", "событие перед записью"),
    ("призаписи", "событие записи"),
    ("onwrite", "событие записи"),
];

/// Модуль команды: обработчик нажатия команды.
const COMMAND_HANDLERS: &[(&str, &str)] = &[
    ("обработкакоманды", "выполнение команды"),
    ("commandprocessing", "выполнение команды"),
];

/// Модуль формы: события, которые платформа вызывает у формы. Часть из них
/// приходит из описания формы (`form_event`), но не все: `ПриСозданииНаСервере`
/// и подобные в описании не перечислены — их платформа зовёт по имени.
const FORM_HANDLERS: &[(&str, &str)] = &[
    ("присозданиинасервере", "создание формы"),
    ("приоткрытии", "открытие формы"),
    ("приповторномоткрытии", "повторное открытие формы"),
    ("причтениинасервере", "чтение объекта в форме"),
    ("передзаписьюнасервере", "запись объекта из формы"),
    ("послезаписинасервере", "запись объекта из формы завершена"),
    ("призакрытии", "закрытие формы"),
    ("передзакрытием", "закрытие формы"),
    ("обработкаоповещения", "оповещение от другого окна"),
    ("обработкавыбора", "выбор значения в форме"),
    (
        "обработкапроверкизаполнениянасервере",
        "проверка заполнения формы",
    ),
    ("oncreateatserver", "создание формы"),
    ("onopen", "открытие формы"),
    ("onreopen", "повторное открытие формы"),
    ("onreadatserver", "чтение объекта в форме"),
    ("beforewriteatserver", "запись объекта из формы"),
    ("afterwriteatserver", "запись объекта из формы завершена"),
    ("onclose", "закрытие формы"),
    ("beforeclose", "закрытие формы"),
    ("notificationprocessing", "оповещение от другого окна"),
    ("choiceprocessing", "выбор значения в форме"),
    ("fillcheckprocessingatserver", "проверка заполнения формы"),
    // Остальные события этого вида модуля по синтакс-помощнику платформы 8.3.24.
    (
        "автоподборпользователейсистемывзаимодействия",
        "автоподбор пользователей системы взаимодействия",
    ),
    (
        "collaborationsystemusersautocomplete",
        "автоподбор пользователей системы взаимодействия",
    ),
    ("внешнеесобытие", "внешнее событие"),
    ("externalevent", "внешнее событие"),
    ("выборзначения", "выбор значения"),
    ("valuechoice", "выбор значения"),
    // У события два русских имени: `ОбработкаАктивизации` у формы и
    // `ОбработкаАктивации` у расширений формы задачи и бизнес-процесса.
    ("обработкаактивации", "активизация формы"),
    ("обработкаактивизации", "активизация формы"),
    ("activationprocessing", "активизация формы"),
    (
        "обработказаписинового",
        "запись нового объекта в другой форме",
    ),
    ("newwriteprocessing", "запись нового объекта в другой форме"),
    (
        "обработканавигационнойссылки",
        "переход по навигационной ссылке",
    ),
    ("urlprocessing", "переход по навигационной ссылке"),
    ("обработкаперехода", "переход по навигационной ссылке"),
    ("navigationprocessing", "переход по навигационной ссылке"),
    (
        "обработкаполучениянавигационнойссылки",
        "получение навигационной ссылки формы",
    ),
    ("urlgetprocessing", "получение навигационной ссылки формы"),
    (
        "обработкаполучениясписканавигационныхссылок",
        "список навигационных ссылок формы",
    ),
    ("urllistgetprocessing", "список навигационных ссылок формы"),
    (
        "обработкаполученияформывыборапользователейсистемывзаимодействия",
        "форма выбора пользователей системы взаимодействия",
    ),
    (
        "collaborationsystemuserschoiceformgetprocessing",
        "форма выбора пользователей системы взаимодействия",
    ),
    (
        "отключениевнешнейкомпонентыприошибке",
        "отключение внешней компоненты при ошибке",
    ),
    (
        "addindetachmentonerror",
        "отключение внешней компоненты при ошибке",
    ),
    ("передвыполнением", "перед выполнением задачи из формы"),
    ("beforeexecute", "перед выполнением задачи из формы"),
    (
        "передзагрузкойвариантанасервере",
        "перед загрузкой варианта отчёта",
    ),
    (
        "beforeloadvariantatserver",
        "перед загрузкой варианта отчёта",
    ),
    (
        "передзагрузкойданныхизнастроекнасервере",
        "перед загрузкой данных из настроек",
    ),
    (
        "beforeloaddatafromsettingsatserver",
        "перед загрузкой данных из настроек",
    ),
    (
        "передзагрузкойпользовательскихнастроекнасервере",
        "перед загрузкой пользовательских настроек",
    ),
    (
        "beforeloadusersettingsatserver",
        "перед загрузкой пользовательских настроек",
    ),
    ("передзаписью", "запись объекта из формы"),
    ("beforewrite", "запись объекта из формы"),
    (
        "передпереоткрытиемсдругогосервера",
        "перед переоткрытием с другого сервера",
    ),
    (
        "beforereopenfromotherserver",
        "перед переоткрытием с другого сервера",
    ),
    ("передстартом", "перед стартом бизнес-процесса"),
    ("beforestart", "перед стартом бизнес-процесса"),
    ("послезаписи", "запись объекта из формы завершена"),
    ("afterwrite", "запись объекта из формы завершена"),
    ("привставкеизбуфераобмена", "вставка из буфера обмена"),
    ("onpastefromclipboard", "вставка из буфера обмена"),
    ("призагрузкевариантанасервере", "загрузка варианта отчёта"),
    ("onloadvariantatserver", "загрузка варианта отчёта"),
    (
        "призагрузкеданныхизнастроекнасервере",
        "загрузка данных из настроек",
    ),
    (
        "onloaddatafromsettingsatserver",
        "загрузка данных из настроек",
    ),
    (
        "призагрузкепользовательскихнастроекнасервере",
        "загрузка пользовательских настроек",
    ),
    (
        "onloadusersettingsatserver",
        "загрузка пользовательских настроек",
    ),
    ("призаписинасервере", "запись объекта из формы"),
    ("onwriteatserver", "запись объекта из формы"),
    (
        "приизменениидоступностиосновногосервера",
        "изменение доступности основного сервера",
    ),
    (
        "onmainserveravailabilitychange",
        "изменение доступности основного сервера",
    ),
    (
        "приизменениипараметровэкрана",
        "изменение параметров экрана",
    ),
    ("onchangedisplaysettings", "изменение параметров экрана"),
    (
        "приобновлениисоставапользовательскихнастроекнасервере",
        "обновление состава пользовательских настроек",
    ),
    (
        "onupdateusersettingsetatserver",
        "обновление состава пользовательских настроек",
    ),
    (
        "припереоткрытиисдругогосервера",
        "переоткрытие с другого сервера",
    ),
    ("onreopenfromotherserver", "переоткрытие с другого сервера"),
    (
        "присохранениивариантанасервере",
        "сохранение варианта отчёта",
    ),
    ("onsavevariantatserver", "сохранение варианта отчёта"),
    (
        "присохраненииданныхвнастройкахнасервере",
        "сохранение данных в настройках",
    ),
    (
        "onsavedatainsettingsatserver",
        "сохранение данных в настройках",
    ),
    (
        "присохранениипользовательскихнастроекнасервере",
        "сохранение пользовательских настроек",
    ),
    (
        "onsaveusersettingsatserver",
        "сохранение пользовательских настроек",
    ),
];

/// Описание привязки, если процедура `proc_name` в модуле `rel_path` — обработчик
/// платформы по соглашению. `None` — не обработчик (обычная процедура модуля).
pub(crate) fn convention(rel_path: &str, proc_name: &str) -> Option<&'static str> {
    let list = match module_kind(rel_path)? {
        "object" => OBJECT_HANDLERS,
        "manager" => MANAGER_HANDLERS,
        "recordset" => RECORDSET_HANDLERS,
        "valuemanager" => VALUE_MANAGER_HANDLERS,
        "command" => COMMAND_HANDLERS,
        "form" => FORM_HANDLERS,
        _ => return None,
    };
    let low = proc_name.to_lowercase();
    list.iter().find(|(n, _)| *n == low).map(|(_, d)| *d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn posting_handler_is_recognized_in_object_module() {
        let d = convention(
            "base/Documents/Реализация/Ext/ObjectModule.bsl",
            "ОбработкаПроведения",
        );
        assert!(d.is_some_and(|d| d.contains("проведение")));
    }

    #[test]
    fn english_handlers_are_recognized_like_russian_ones() {
        let object = "base/Documents/GoodsIssueNote/Ext/ObjectModule.bsl";
        assert!(convention(object, "Posting").is_some_and(|d| d.contains("проведение")));
        assert!(convention(object, "BeforeWrite").is_some());
        assert!(convention(
            "base/Documents/GoodsIssueNote/Forms/DocumentForm/Ext/Form/Module.bsl",
            "OnCreateAtServer"
        )
        .is_some());
        assert!(convention(
            "base/AccumulationRegisters/ProductStock/Ext/RecordSetModule.bsl",
            "OnWrite"
        )
        .is_some());
        assert!(convention(
            "base/Catalogs/Products/Ext/ManagerModule.bsl",
            "FormGetProcessing"
        )
        .is_some());
    }

    /// Таблицы сверены с синтакс-помощником: события, которых в нём нет, не
    /// опознаются, а частые и прежде пропущенные — опознаются.
    #[test]
    fn tables_follow_the_syntax_helper() {
        let constant = "base/Constants/UseVAT/Ext/ValueManagerModule.bsl";
        assert!(convention(constant, "OnWrite").is_some());
        assert!(convention(constant, "ПередЗаписью").is_some());
        assert!(convention(constant, "ОбработкаПолученияДанныхВыбора").is_none());
        assert!(convention(
            "base/Reports/Sales/Ext/ObjectModule.bsl",
            "ПриКомпоновкеРезультата"
        )
        .is_some());
        let manager = "base/Catalogs/Products/Ext/ManagerModule.bsl";
        assert!(convention(manager, "PresentationGetProcessing").is_some());
        assert!(convention(manager, "ОбработкаВыбора").is_none());
        let object = "base/Catalogs/Products/Ext/ObjectModule.bsl";
        assert!(convention(object, "ПриУстановкеНовогоКода").is_some());
        assert!(convention(object, "ПослеЗаписи").is_none());
        let form = "base/Catalogs/Products/Forms/ItemForm/Ext/Form/Module.bsl";
        assert!(convention(form, "AfterWrite").is_some());
        assert!(convention(form, "ПриЗагрузкеДанныхИзНастроекНаСервере").is_some());
    }

    /// Выгрузка Конфигуратора кладёт модуль команды в `.../Ext/CommandModule.bsl`.
    #[test]
    fn command_module_of_a_dump_is_recognized() {
        for path in [
            "base/Catalogs/Контрагенты/Commands/Открыть/Ext/CommandModule.bsl",
            "base/CommonCommands/Печать/Ext/CommandModule.bsl",
        ] {
            assert!(convention(path, "ОбработкаКоманды").is_some(), "{path}");
            assert!(convention(path, "CommandProcessing").is_some(), "{path}");
        }
    }

    /// Выгрузка 1C:EDT кладёт модуль прямо в папку объекта, без `Ext`:
    /// `Documents/<Имя>/ObjectModule.bsl`, `…/Forms/<Форма>/Module.bsl`.
    #[test]
    fn edt_layout_modules_are_recognized() {
        for (path, name) in [
            (
                "src/Documents/Реализация/ObjectModule.bsl",
                "ОбработкаПроведения",
            ),
            (
                "src/Catalogs/Products/ManagerModule.bsl",
                "FormGetProcessing",
            ),
            (
                "src/InformationRegisters/Цены/RecordSetModule.bsl",
                "ПередЗаписью",
            ),
            ("src/Constants/UseVAT/ValueManagerModule.bsl", "OnWrite"),
            (
                "src/Documents/Заказ/Commands/Печать/CommandModule.bsl",
                "ОбработкаКоманды",
            ),
            (
                "src/Documents/Заказ/Forms/ФормаДокумента/Module.bsl",
                "ПриСозданииНаСервере",
            ),
            ("src/CommonForms/ВыборПериода/Module.bsl", "OnOpen"),
            ("src/Catalogs/Products/Forms/Ext/Module.bsl", "OnOpen"),
            ("src/CommonForms/Ext/Module.bsl", "OnOpen"),
        ] {
            assert!(convention(path, name).is_some(), "{path}");
        }
        // Общий модуль и модуль сервиса в EDT тоже `Module.bsl` — это не форма.
        for path in [
            "src/CommonModules/Обмен/Module.bsl",
            "src/HTTPServices/Обмен/Module.bsl",
        ] {
            assert_eq!(convention(path, "ПередЗаписью"), None, "{path}");
        }
    }

    /// Общая форма — тоже форма: `CommonForms/<Имя>/Ext/Form/Module.bsl`.
    #[test]
    fn common_form_module_is_recognized() {
        let form = "base/CommonForms/ВыборПериода/Ext/Form/Module.bsl";
        assert!(convention(form, "ПриСозданииНаСервере").is_some());
        assert!(convention(form, "NotificationProcessing").is_some());
        assert_eq!(convention(form, "ЗаполнитьПериод"), None);
    }

    /// Форму определяет хвост пути, а не первый сегмент `Forms`: слева от него
    /// может не быть папки вида (выгрузка внешней обработки в корне репозитория),
    /// а `Forms` и `CommonForms` бывают именами объектов.
    #[test]
    fn form_module_is_recognized_by_path_tail() {
        for path in [
            "Загрузка/Forms/Форма/Ext/Form/Module.bsl",
            "base/Catalogs/Forms/Forms/ФормаЭлемента/Ext/Form/Module.bsl",
            "base/Catalogs/CommonForms/Forms/ФормаЭлемента/Ext/Form/Module.bsl",
            "src/Catalogs/Forms/Forms/ФормаЭлемента/Module.bsl",
        ] {
            assert!(convention(path, "ПриОткрытии").is_some(), "{path}");
        }
        // Общий модуль и сервис с именем `Forms` формой не становятся.
        for path in [
            "base/CommonModules/Forms/Ext/Module.bsl",
            "base/HTTPServices/Forms/Ext/Module.bsl",
            "base/Bots/Forms/Ext/Module.bsl",
            "base/Bots/CommonForms/Ext/Module.bsl",
            "base/IntegrationServices/Forms/Ext/Module.bsl",
            "base/IntegrationServices/CommonForms/Ext/Module.bsl",
            "src/cf/CommonModules/Forms/Ext/Module.bsl",
            "src/cf/Bots/Forms/Ext/Module.bsl",
            "src/CommonModules/Forms/Module.bsl",
        ] {
            assert_eq!(convention(path, "ПриОткрытии"), None, "{path}");
        }
    }

    #[test]
    fn misspelled_russian_names_are_matched_by_their_real_spelling() {
        let object = "base/Documents/Реализация/Ext/ObjectModule.bsl";
        assert!(convention(object, "ПриУстановкеНовогоНомера").is_some());
        let form = "base/Documents/Реализация/Forms/ФормаДокумента/Ext/Form/Module.bsl";
        for name in [
            "ПослеЗаписиНаСервере",
            "ПриПовторномОткрытии",
            "ОбработкаПроверкиЗаполненияНаСервере",
        ] {
            assert!(convention(form, name).is_some(), "{name}");
        }
    }

    #[test]
    fn same_name_in_common_module_is_not_a_handler() {
        // `ПередЗаписью` в общем модуле — обычная процедура: её кто-то зовёт кодом.
        assert_eq!(
            convention("base/CommonModules/Обмен/Ext/Module.bsl", "ПередЗаписью"),
            None
        );
    }

    #[test]
    fn form_and_command_modules_are_recognized() {
        assert!(convention(
            "base/Documents/X/Forms/ФормаДокумента/Ext/Form/Module.bsl",
            "ПриСозданииНаСервере"
        )
        .is_some());
        assert!(convention(
            "base/Documents/X/Forms/ФормаДокумента/Ext/Form/Command/Module.bsl",
            "ОбработкаКоманды"
        )
        .is_some());
        assert!(convention(
            "base/Documents/X/Ext/Command/Module.bsl",
            "ОбработкаКоманды"
        )
        .is_some());
    }

    /// Имя в таблице записано в нижнем регистре (с ним сравнивается имя процедуры)
    /// и встречается в ней один раз.
    #[test]
    fn table_names_are_lowercase_and_unique() {
        for (kind, table) in [
            ("object", OBJECT_HANDLERS),
            ("manager", MANAGER_HANDLERS),
            ("recordset", RECORDSET_HANDLERS),
            ("valuemanager", VALUE_MANAGER_HANDLERS),
            ("command", COMMAND_HANDLERS),
            ("form", FORM_HANDLERS),
        ] {
            let mut seen = std::collections::HashSet::new();
            for (name, _) in table {
                assert_eq!(*name, name.to_lowercase(), "{kind}: {name}");
                assert!(seen.insert(*name), "{kind}: повтор {name}");
            }
        }
    }

    #[test]
    fn unknown_procedure_is_not_a_handler() {
        assert_eq!(
            convention("base/Documents/X/Ext/ObjectModule.bsl", "ЗаполнитьТовары"),
            None
        );
    }
}
