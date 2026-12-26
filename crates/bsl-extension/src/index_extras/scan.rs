//! Единый обход дерева репозитория для XML-слоя надстройки.
//!
//! До этого модуля каждая фаза слоя ходила по дереву сама: `sub_config_roots`
//! вызывался восемь раз, `index_metadata_forms` / `index_object_templates` /
//! `index_metadata_modules` обходили весь репозиторий целиком, остальные — свои
//! подкаталоги. На 90 тыс. файлов это больше десяти полных обходов, каждый со
//! `stat`-ом на Windows. Здесь дерево обходится ОДИН раз, а фазы получают
//! готовые списки файлов по категориям.
//!
//! Области выгрузки определяются соседним `Configuration.xml` независимо от
//! глубины. Основные области идут перед расширениями, сохраняя приоритет
//! основной конфигурации при заимствовании объектов.

use code_index_core::indexer::form_bin::{is_bsl_module, is_form_bin};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use walkdir::WalkDir;

use super::common::{sort_base_first, DirFilter, ALL_OBJECT_FOLDERS};

/// Результат одного обхода: пути файлов, разложенные по категориям.
pub(crate) struct RepoScan {
    pub(crate) repo_root: PathBuf,
    /// `Configuration.xml` областей выгрузки, base-first (как `sub_roots`).
    pub(crate) config_paths: Vec<PathBuf>,
    /// Корни sub-config (родители `config_paths`), base-first.
    pub(crate) sub_roots: Vec<PathBuf>,
    /// Множество `sub_roots` для быстрой проверки принадлежности.
    sub_root_set: HashSet<PathBuf>,
    /// XML, лежащий ПРЯМО в дочерней папке sub-root — корневые описания
    /// объектов (`<sub>/<ПапкаТипа>/<Имя>.xml`). Сюда же попадают
    /// `<sub>/Subsystems/<Имя>.xml` и `<sub>/DefinedTypes/<Имя>.xml` — их
    /// читает и проход синонимов, как и раньше.
    pub(crate) root_xmls: Vec<PathBuf>,
    /// XML прямо внутри каталога `Subsystems` (верхние и вложенные).
    pub(crate) nested_subsystems: Vec<PathBuf>,
    /// `<sub>/ExchangePlans/<Имя>/Ext/Content.xml`.
    pub(crate) exchange_content: Vec<PathBuf>,
    /// `<sub>/DefinedTypes/<Имя>.xml`.
    pub(crate) defined_types: Vec<PathBuf>,
    /// `<sub>/FunctionalOptions/<Имя>.xml`.
    pub(crate) functional_options: Vec<PathBuf>,
    /// `Roles/**/Rights.xml`.
    pub(crate) rights_files: Vec<PathBuf>,
    /// Описания форм: `Form.xml` управляемых и `Form.bin` обычных.
    pub(crate) form_xmls: Vec<PathBuf>,
    /// Корни проектов EDT и описания их форм, собранные тем же обходом.
    pub(crate) edt_roots: HashSet<PathBuf>,
    pub(crate) edt_forms: Vec<PathBuf>,
    /// Описания форм `<...>/Forms/<Имя>.xml` (сосед папки формы) — источник
    /// UUID формы для перечня модулей, когда `Form.xml` лежит глубже.
    pub(crate) form_descriptors: Vec<PathBuf>,
    /// Подписки в корне области выгрузки, независимо от глубины области.
    pub(crate) event_sub_xmls: Vec<PathBuf>,
    /// Описания макетов `<...>/Templates/<Имя>.xml`.
    pub(crate) template_descriptors: Vec<PathBuf>,
    /// Все `.bsl` файлы репозитория.
    pub(crate) bsl_files: Vec<PathBuf>,
    /// Содержимое макетов (`<...>/Ext/Template.*`) и предопределённые элементы
    /// (`<Объект>/Ext/Predefined.xml`) — вход фаз надстройки, который не попадает
    /// в XML/BSL-категории выше (например, `Template.dcs`), но обязан входить в
    /// отпечаток возобновления: иначе правка только содержимого макета или
    /// предопределённых не сдвинула бы отпечаток и фаза была бы пропущена.
    pub(crate) content_files: Vec<PathBuf>,
    /// XML вне папок видов: среди них описания внешних обработок (`externals.rs`).
    pub(crate) loose_xmls: Vec<PathBuf>,
    /// Все `ConfigDumpInfo.xml` (по одному на область выгрузки).
    pub(crate) dump_info_files: Vec<PathBuf>,
}

/// Содержимое макета или предопределённые внутри `Ext`.
fn is_content_file(path: &Path) -> bool {
    let in_ext = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .is_some_and(|p| p.eq_ignore_ascii_case("Ext"));
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    in_ext && (name == "predefined.xml" || name == "template" || name.starts_with("template."))
}

/// Читает ли слой этот файл выгрузки Конфигуратора: такие файлы входят в отпечаток.
pub(crate) fn is_layer_input(path: &Path) -> bool {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    ext.eq_ignore_ascii_case("xml") || is_bsl_module(path) || is_content_file(path)
}

impl RepoScan {
    /// Обойти репозиторий один раз и разложить найденные файлы по категориям.
    pub(crate) fn build(repo_root: &Path) -> Self {
        Self::build_in(repo_root, &[repo_root.to_path_buf()])
    }

    /// То же, но обойти только папки `dirs`. Вложенные друг в друга не передавать:
    /// их файлы попали бы в списки дважды.
    pub(crate) fn build_in(repo_root: &Path, dirs: &[PathBuf]) -> Self {
        let filter = DirFilter::load(repo_root);

        // Конфигурации собираются тем же обходом, что остальные XML.
        let mut config_paths: Vec<PathBuf> = Vec::new();
        let mut edt_roots = HashSet::new();
        let mut edt_forms = Vec::new();

        // 3. Один полный обход: собираем только нужные расширения.
        let mut xml_all: Vec<PathBuf> = Vec::new();
        let mut bsl_files: Vec<PathBuf> = Vec::new();
        let mut content_files: Vec<PathBuf> = Vec::new();
        for entry in dirs.iter().flat_map(|dir| {
            WalkDir::new(dir)
                .into_iter()
                .filter_entry(|e| filter.allows(e))
                .filter_map(|e| e.ok())
        }) {
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            match entry.file_name().to_str() {
                Some("Configuration.xml")
                    if !path.parent().is_some_and(super::is_unpacked_area) =>
                {
                    config_paths.push(path.to_path_buf())
                }
                Some("Configuration.mdo") => {
                    if let Some(src) = super::edt_forms::marker_root(path) {
                        edt_roots.insert(src.to_path_buf());
                    }
                }
                Some("Form.form") => edt_forms.push(path.to_path_buf()),
                _ => {}
            }
            match path.extension().and_then(|e| e.to_str()) {
                Some(ext) if ext.eq_ignore_ascii_case("xml") => xml_all.push(path.to_path_buf()),
                _ if is_bsl_module(path) => bsl_files.push(path.to_path_buf()),
                _ => {}
            }
            if is_content_file(path) {
                content_files.push(path.to_path_buf());
            }
        }

        // Корни определяются по Configuration.xml, а не глубине пути.
        let mut sub_roots: Vec<PathBuf> = config_paths
            .iter()
            .filter_map(|p| p.parent().map(Path::to_path_buf))
            .collect();
        sort_base_first(repo_root, &mut sub_roots);
        let config_paths = sub_roots
            .iter()
            .map(|root| root.join("Configuration.xml"))
            .collect();
        let sub_root_set = sub_roots.iter().cloned().collect();

        // 4. Классификация. Файл может попадать в НЕСКОЛЬКО категорий: корневой
        //    XML типа одновременно читают связи данных, структура, синонимы и
        //    UUID модулей — категории не взаимоисключающие.
        let mut scan = Self {
            repo_root: repo_root.to_path_buf(),
            config_paths,
            sub_roots,
            sub_root_set,
            root_xmls: Vec::new(),
            nested_subsystems: Vec::new(),
            exchange_content: Vec::new(),
            defined_types: Vec::new(),
            functional_options: Vec::new(),
            rights_files: Vec::new(),
            // Обычная форма описана тем же файлом, где лежит её модуль.
            form_xmls: bsl_files
                .iter()
                .filter(|path| is_form_bin(path))
                .cloned()
                .collect(),
            edt_roots,
            edt_forms,
            form_descriptors: Vec::new(),
            event_sub_xmls: Vec::new(),
            template_descriptors: Vec::new(),
            bsl_files,
            content_files,
            loose_xmls: Vec::new(),
            dump_info_files: Vec::new(),
        };

        for path in &xml_all {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name == "Configuration.xml" {
                continue;
            }
            if name == "ConfigDumpInfo.xml" {
                scan.dump_info_files.push(path.clone());
                continue;
            }
            let parent = path.parent();
            let parent_name = parent
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
                .unwrap_or("");
            // «Корневой» XML типа: файл лежит прямо в дочерней папке sub-root.
            let in_root_xml = parent
                .and_then(|p| p.parent())
                .is_some_and(|gp| scan.sub_root_set.contains(gp));
            if in_root_xml {
                scan.root_xmls.push(path.clone());
            }

            match name {
                "Form.xml" if is_form_content_xml(path) => scan.form_xmls.push(path.clone()),
                "Rights.xml" => scan.rights_files.push(path.clone()),
                "Content.xml" if is_exchange_content(path, &scan.sub_root_set) => {
                    scan.exchange_content.push(path.clone())
                }
                _ => {}
            }

            match parent_name {
                "Subsystems" => scan.nested_subsystems.push(path.clone()),
                "Forms" => scan.form_descriptors.push(path.clone()),
                "Templates" => scan.template_descriptors.push(path.clone()),
                "EventSubscriptions" => {
                    if in_root_xml || rel_depth(repo_root, path) <= 4 {
                        scan.event_sub_xmls.push(path.clone());
                    }
                }
                "DefinedTypes" if in_root_xml => scan.defined_types.push(path.clone()),
                "FunctionalOptions" if in_root_xml => scan.functional_options.push(path.clone()),
                "Ext" | "Commands" | "CommonForms" | "Form" => {}
                _ if ALL_OBJECT_FOLDERS
                    .iter()
                    .any(|(name, _)| *name == parent_name) => {}
                _ => scan.loose_xmls.push(path.clone()),
            }
        }

        scan
    }

    /// Ближайший к файлу корень sub-config (самый длинный из префиксов).
    /// `None` — файл лежит вне областей выгрузки (например, внешние обработки
    /// рядом с репозиторием).
    pub(crate) fn sub_root_of<'a>(&'a self, path: &'a Path) -> Option<&'a Path> {
        let mut dir = path.parent();
        while let Some(d) = dir {
            if self.sub_root_set.contains(d) {
                return Some(d);
            }
            if d == self.repo_root {
                break;
            }
            dir = d.parent();
        }
        None
    }

    /// Разложить элементы по областям выгрузки за один проход, порядок внутри
    /// области исходный. Отбор списка заново для каждой области на репозитории
    /// с сотнями внешних обработок (у каждой свой корень) занимал секунды.
    pub(crate) fn by_sub_root<'a, T>(
        &'a self,
        items: &'a [T],
        path: impl Fn(&'a T) -> &'a Path,
    ) -> HashMap<&'a Path, Vec<&'a T>> {
        let mut groups: HashMap<&'a Path, Vec<&'a T>> = HashMap::new();
        for item in items {
            if let Some(sub_root) = self.sub_root_of(path(item)) {
                groups.entry(sub_root).or_default().push(item);
            }
        }
        groups
    }
}

/// Описание управляемой формы: `.../Forms/<Имя>/Ext/Form.xml` или
/// `CommonForms/<Имя>/Ext/Form.xml`. Форма с именем `Form` (обычное имя в
/// английских конфигурациях) даёт ещё и файл метаданных `.../Forms/Form.xml`
/// рядом с папкой формы — это не описание формы. У обычной формы описание —
/// `Ext/Form.bin`.
pub(crate) fn is_form_content_xml(path: &Path) -> bool {
    if is_form_bin(path) {
        return true;
    }
    path.file_name().and_then(|n| n.to_str()) == Some("Form.xml")
        && !matches!(
            path.parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str()),
            Some("Forms" | "CommonForms")
        )
}

/// `.../ExchangePlans/<Имя>/Ext/Content.xml` внутри области выгрузки.
fn is_exchange_content(path: &Path, sub_roots: &HashSet<PathBuf>) -> bool {
    let ext_dir = match path.parent() {
        Some(p) => p,
        None => return false,
    };
    if ext_dir.file_name().and_then(|s| s.to_str()) != Some("Ext") {
        return false;
    }
    let ep_dir = match ext_dir.parent().and_then(|p| p.parent()) {
        Some(p) => p,
        None => return false,
    };
    if ep_dir.file_name().and_then(|s| s.to_str()) != Some("ExchangePlans") {
        return false;
    }
    ep_dir.parent().is_some_and(|sub| sub_roots.contains(sub))
}

/// Глубина пути относительно корня репозитория (в компонентах).
fn rel_depth(repo_root: &Path, path: &Path) -> usize {
    path.strip_prefix(repo_root)
        .map(|r| r.components().count())
        .unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, content).unwrap();
    }

    #[test]
    fn классифицирует_категории_выгрузки() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        write(&repo.join("base").join("Configuration.xml"), "<x/>");
        write(&repo.join("base").join("ConfigDumpInfo.xml"), "<x/>");
        write(
            &repo.join("base").join("Catalogs").join("Товары.xml"),
            "<x/>",
        );
        write(
            &repo
                .join("base")
                .join("Catalogs")
                .join("Товары")
                .join("Forms")
                .join("Форма")
                .join("Ext")
                .join("Form.xml"),
            "<x/>",
        );
        write(
            &repo
                .join("base")
                .join("Catalogs")
                .join("Товары")
                .join("Forms")
                .join("Форма.xml"),
            "<x/>",
        );
        write(
            &repo
                .join("base")
                .join("Catalogs")
                .join("Товары")
                .join("Templates")
                .join("Печать.xml"),
            "<x/>",
        );
        write(
            &repo
                .join("base")
                .join("Catalogs")
                .join("Товары")
                .join("Templates")
                .join("Печать")
                .join("Ext")
                .join("Template.dcs"),
            "<x/>",
        );
        write(
            &repo
                .join("base")
                .join("Catalogs")
                .join("Товары")
                .join("Ext")
                .join("Predefined.xml"),
            "<x/>",
        );
        write(
            &repo
                .join("base")
                .join("Subsystems")
                .join("Продажи")
                .join("Subsystems")
                .join("Опт.xml"),
            "<x/>",
        );
        write(
            &repo
                .join("base")
                .join("EventSubscriptions")
                .join("Подписка.xml"),
            "<x/>",
        );
        write(
            &repo
                .join("base")
                .join("Roles")
                .join("Админ")
                .join("Ext")
                .join("Rights.xml"),
            "<x/>",
        );
        write(
            &repo.join("base").join("DefinedTypes").join("Тип.xml"),
            "<x/>",
        );
        write(
            &repo
                .join("base")
                .join("FunctionalOptions")
                .join("Опция.xml"),
            "<x/>",
        );
        write(
            &repo
                .join("base")
                .join("ExchangePlans")
                .join("Обмен")
                .join("Ext")
                .join("Content.xml"),
            "<x/>",
        );
        write(
            &repo
                .join("base")
                .join("CommonModules")
                .join("Общий")
                .join("Ext")
                .join("Module.bsl"),
            "",
        );
        write(
            &repo
                .join("base")
                .join("CommonModules")
                .join("Заглавный")
                .join("Ext")
                .join("Module.BSL"),
            "",
        );

        let scan = RepoScan::build(&repo);

        assert_eq!(scan.sub_roots.len(), 1);
        assert_eq!(scan.config_paths.len(), 1);
        assert_eq!(
            scan.root_xmls.len(),
            4,
            "Товары, Тип, Опция, Подписка (EventSubscriptions — тоже папка типа)"
        );
        assert_eq!(scan.nested_subsystems.len(), 1, "Опт");
        assert_eq!(scan.form_xmls.len(), 1);
        assert_eq!(scan.form_descriptors.len(), 1);
        assert_eq!(scan.template_descriptors.len(), 1);
        assert_eq!(scan.event_sub_xmls.len(), 1);
        assert_eq!(scan.rights_files.len(), 1);
        assert_eq!(scan.defined_types.len(), 1);
        assert_eq!(scan.functional_options.len(), 1);
        assert_eq!(scan.exchange_content.len(), 1);
        assert_eq!(
            scan.bsl_files.len(),
            2,
            "Module.bsl и Module.BSL — расширение матчится регистронезависимо"
        );
        assert_eq!(scan.dump_info_files.len(), 1);
        assert_eq!(
            scan.content_files.len(),
            2,
            "содержимое макета (Template.dcs) и предопределённые — вход фаз, \
             не попавший в XML/BSL-категории"
        );
    }

    #[test]
    fn base_идёт_раньше_расширений() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        write(
            &repo
                .join("extensions")
                .join("EF_A")
                .join("Configuration.xml"),
            "<x/>",
        );
        write(&repo.join("base").join("Configuration.xml"), "<x/>");

        let scan = RepoScan::build(&repo);
        assert_eq!(scan.sub_roots.len(), 2);
        assert!(
            scan.sub_roots[0].ends_with("base"),
            "base должен идти первым: {:?}",
            scan.sub_roots
        );
    }
}
