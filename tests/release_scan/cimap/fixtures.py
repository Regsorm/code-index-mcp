"""Эталонные репозитории: известно заранее, что в них лежит, поэтому любой
ответ сервера можно сверить с правдой, а не «похоже на рабочее».

* poly      — 14 языков, один и тот же смысловой каркас в каждом файле;
* cfg       — конфигурация 1С в формате выгрузки Конфигуратора (XML);
* edt       — ТА ЖЕ конфигурация в формате 1C:EDT (.mdo): ответы обязаны совпасть;
* git       — репозиторий с известной историей из четырёх коммитов;
* gitbsl    — та же конфигурация 1С под git, два коммита;
* tricky    — конфигурация 1С с каверзным модулем и общей формой;
* hard      — каверзные конструкции остальных языков (cimap/hard.py).
"""

from __future__ import annotations

import os
import subprocess
from pathlib import Path

# ───────────────────────────── poly: 14 языков ──────────────────────────────
# В каждом файле: функция alpha_<x> вызывает beta_<x>; класс Gamma<X> c методом,
# который вызывает alpha_<x>; один импорт. Имена уникальны на язык, поэтому
# чужой ответ не может случайно подойти.

POLY: dict[str, dict] = {
    "python": {
        "path": "src/py/sample.py",
        "text": '''import json
from os import path as ospath


def beta_py(value):
    """Возвращает удвоенное значение python."""
    return value * 2


def alpha_py(value):
    """Считает итог python."""
    total = beta_py(value)
    return total + 1


class BasePy:
    pass


class GammaPy(BasePy):
    """Обработчик python."""

    def run_py(self, value):
        return alpha_py(value)


LIMIT_PY = 10
''',
        "alpha": "alpha_py", "beta": "beta_py", "cls": "GammaPy", "method": "run_py",
        "import": "json", "base": "BasePy", "var": "LIMIT_PY",
    },
    "javascript": {
        "path": "src/js/sample.js",
        "text": '''import { readFile } from "fs";

function beta_js(value) {
  return value * 2;
}

function alpha_js(value) {
  const total = beta_js(value);
  return total + 1;
}

class BaseJs {}

class GammaJs extends BaseJs {
  run_js(value) {
    return alpha_js(value);
  }
}

const LIMIT_JS = 10;
''',
        "alpha": "alpha_js", "beta": "beta_js", "cls": "GammaJs", "method": "run_js",
        "import": "fs", "base": "BaseJs", "var": "LIMIT_JS",
    },
    "typescript": {
        "path": "src/ts/sample.ts",
        "text": '''import { readFile } from "node:fs";

function beta_ts(value: number): number {
  return value * 2;
}

export function alpha_ts(value: number): number {
  const total = beta_ts(value);
  return total + 1;
}

class BaseTs {}

export class GammaTs extends BaseTs {
  run_ts(value: number): number {
    return alpha_ts(value);
  }
}
''',
        "alpha": "alpha_ts", "beta": "beta_ts", "cls": "GammaTs", "method": "run_ts",
        "import": "node:fs", "base": "BaseTs",
    },
    "java": {
        "path": "src/java/Sample.java",
        "text": '''package sample;

import java.util.List;

class BaseJava {}

public class GammaJava extends BaseJava {
    static int beta_java(int value) {
        return value * 2;
    }

    static int alpha_java(int value) {
        int total = beta_java(value);
        return total + 1;
    }

    int run_java(int value) {
        return alpha_java(value);
    }
}
''',
        "alpha": "alpha_java", "beta": "beta_java", "cls": "GammaJava", "method": "run_java",
        "import": "java.util.List", "base": "BaseJava",
    },
    "rust": {
        "path": "src/rs/sample.rs",
        "text": '''use std::collections::HashMap;

fn beta_rs(value: i32) -> i32 {
    value * 2
}

/// Считает итог rust.
pub fn alpha_rs(value: i32) -> i32 {
    let total = beta_rs(value);
    total + 1
}

pub struct GammaRs {
    limit: i32,
}

impl GammaRs {
    pub fn run_rs(&self, value: i32) -> i32 {
        alpha_rs(value)
    }
}
''',
        "alpha": "alpha_rs", "beta": "beta_rs", "cls": "GammaRs", "method": "run_rs",
        "import": "std::collections::HashMap",
    },
    "go": {
        "path": "src/go/sample.go",
        "text": '''package sample

import "fmt"

func beta_go(value int) int {
	return value * 2
}

// alpha_go считает итог go.
func alpha_go(value int) int {
	total := beta_go(value)
	fmt.Println(total)
	return total + 1
}

type GammaGo struct {
	Limit int
}

func (g *GammaGo) run_go(value int) int {
	return alpha_go(value)
}
''',
        "alpha": "alpha_go", "beta": "beta_go", "cls": "GammaGo", "method": "run_go",
        "import": "fmt",
    },
    "php": {
        "path": "src/php/sample.php",
        "text": '''<?php
use App\\Base\\BasePhp;

function beta_php($value) {
    return $value * 2;
}

function alpha_php($value) {
    $total = beta_php($value);
    return $total + 1;
}

class GammaPhp extends BasePhp {
    public function run_php($value) {
        return alpha_php($value);
    }
}
''',
        "alpha": "alpha_php", "beta": "beta_php", "cls": "GammaPhp", "method": "run_php",
        "import": "App\\Base\\BasePhp", "base": "BasePhp",
    },
    "c": {
        "path": "src/c/sample.c",
        "text": '''#include <stdio.h>

struct GammaC {
    int limit;
};

int beta_c(int value) {
    return value * 2;
}

int alpha_c(int value) {
    int total = beta_c(value);
    return total + 1;
}

int run_c(int value) {
    return alpha_c(value);
}
''',
        "alpha": "alpha_c", "beta": "beta_c", "cls": "GammaC", "method": "run_c",
        "import": "stdio.h",
    },
    "cpp": {
        "path": "src/cpp/sample.cpp",
        "text": '''#include <vector>

int beta_cpp(int value) {
    return value * 2;
}

int alpha_cpp(int value) {
    int total = beta_cpp(value);
    return total + 1;
}

class BaseCpp {};

class GammaCpp : public BaseCpp {
public:
    int run_cpp(int value) {
        return alpha_cpp(value);
    }
};
''',
        "alpha": "alpha_cpp", "beta": "beta_cpp", "cls": "GammaCpp", "method": "run_cpp",
        "import": "vector", "base": "BaseCpp",
    },
    "csharp": {
        "path": "src/cs/Sample.cs",
        "text": '''using System.Text;

namespace Sample
{
    class BaseCs {}

    class GammaCs : BaseCs
    {
        static int beta_cs(int value)
        {
            return value * 2;
        }

        static int alpha_cs(int value)
        {
            int total = beta_cs(value);
            return total + 1;
        }

        int run_cs(int value)
        {
            return alpha_cs(value);
        }
    }
}
''',
        "alpha": "alpha_cs", "beta": "beta_cs", "cls": "GammaCs", "method": "run_cs",
        "import": "System.Text", "base": "BaseCs",
    },
    "ruby": {
        "path": "src/rb/sample.rb",
        "text": '''require "json"

def beta_rb(value)
  value * 2
end

def alpha_rb(value)
  total = beta_rb(value)
  total + 1
end

class BaseRb
end

class GammaRb < BaseRb
  def run_rb(value)
    alpha_rb(value)
  end
end
''',
        "alpha": "alpha_rb", "beta": "beta_rb", "cls": "GammaRb", "method": "run_rb",
        "import": "json", "base": "BaseRb",
    },
    "swift": {
        "path": "src/swift/sample.swift",
        "text": '''import Foundation

func beta_swift(value: Int) -> Int {
    return value * 2
}

func alpha_swift(value: Int) -> Int {
    let total = beta_swift(value: value)
    return total + 1
}

class BaseSwift {}

class GammaSwift: BaseSwift {
    func run_swift(value: Int) -> Int {
        return alpha_swift(value: value)
    }
}
''',
        "alpha": "alpha_swift", "beta": "beta_swift", "cls": "GammaSwift", "method": "run_swift",
        "import": "Foundation", "base": "BaseSwift",
    },
    "html": {
        "path": "web/page.html",
        "text": '''<!DOCTYPE html>
<html>
<head>
  <link href="style.css" rel="stylesheet">
  <script src="app.js"></script>
</head>
<body>
  <div id="cart_html" class="box wide">Корзина</div>
  <form id="login_html"><input name="user_html"></form>
</body>
</html>
''',
        "cls": "cart_html", "import": "app.js", "var": "user_html",
    },
}

POLY_TEXT = {
    "docs/guide.md": "# Руководство\n\nПроверочная строка маркер_ёлка для полнотекстового поиска.\nВторая строка про acceptance pipeline.\n",
    "docs/settings.yaml": "service:\n  name: poly_yaml_service\n  port: 8080\n",
    "docs/config.json": '{\n  "poly_json_key": "value",\n  "percent": "100%_done"\n}\n',
}

# Одноимённые функции в разных файлах, цепочка вызовов через файлы, «горячая»
# функция и файл с длинной выдачей: на них проверяются limit, path_glob, пути.
POLY_GRAPH = {
    "src/graph/chain_a.py": '''def step_one():
    return step_two()


def step_two():
    return step_three()


def step_three():
    return hot_target()


def isolated_leaf():
    return 0
''',
    "src/graph/hot.py": "def hot_target():\n    return 1\n\n\n"
    + "\n\n".join(f"def hot_caller_{i:02d}():\n    return hot_target()\n" for i in range(30)),
    "src/graph/dup_left.py": '''def same_name():
    return left_only()


def left_only():
    return 1
''',
    "src/graph/dup_right.py": '''def same_name():
    return right_only()


def right_only():
    return 2
''',
}


def poly_files() -> dict[str, str]:
    files = {spec["path"]: spec["text"] for spec in POLY.values()}
    files.update(POLY_TEXT)
    files.update(POLY_GRAPH)
    return files


# ───────────────────────────── 1С: одна модель, два формата ─────────────────

CFG_NAME = "ПроверочнаяКонфигурация"

M_ORDERS = '''// Рассчитывает сумму строки заказа покупателя.
//
Функция РассчитатьСумму(Количество, Цена) Экспорт
    Возврат ОкруглитьСумму(Количество * Цена);
КонецФункции

Функция ОкруглитьСумму(Сумма)
    Возврат Окр(Сумма, 2);
КонецФункции

// Полный цикл обработки заказа.
Процедура ОбработатьЗаказ(Заказ) Экспорт
    Сумма = РассчитатьСумму(2, 10);
    ОбщегоНазначения.СообщитьПользователю("Заказ обработан");
КонецПроцедуры

Процедура ПередЗаписьюЗаказа(Источник, Отказ) Экспорт
    ОбработатьЗаказ(Источник);
КонецПроцедуры
'''

M_COMMON = '''// Выводит сообщение пользователю.
Процедура СообщитьПользователю(Текст) Экспорт
    Сообщить(Текст);
КонецПроцедуры

Процедура ПриЗаписиКонтрагента(Источник, Отказ) Экспорт
КонецПроцедуры

Функция НайтиКонтрагента(ИНН) Экспорт
    Запрос = Новый Запрос;
    Запрос.Текст = "ВЫБРАТЬ Ссылка ИЗ Справочник.Контрагенты ГДЕ ИНН = &ИНН";
    Возврат Запрос.Выполнить();
КонецФункции
'''

M_ORDER_OBJECT = '''Процедура ОбработкаПроведения(Отказ, РежимПроведения)
    РаботаСЗаказами.ОбработатьЗаказ(ЭтотОбъект);
    Движения.ТоварыНаСкладах.Записывать = Истина;
    Для Каждого Строка Из Товары Цикл
        Движение = Движения.ТоварыНаСкладах.Добавить();
        Движение.ВидДвижения = ВидДвиженияНакопления.Расход;
        Движение.Номенклатура = Строка.Номенклатура;
        Движение.Количество = Строка.Количество;
    КонецЦикла;
КонецПроцедуры
'''

M_ORDER_MANAGER = '''Функция ТекстЗапросаЗаказов() Экспорт
    Возврат "ВЫБРАТЬ Ссылка ИЗ Документ.ЗаказКлиента";
КонецФункции
'''

M_ORDER_FORM = '''&НаКлиенте
Процедура ПриОткрытии(Отказ)
    ОбновитьИтоги();
КонецПроцедуры

&НаКлиенте
Процедура СкладПриИзменении(Элемент)
    ОбновитьИтоги();
КонецПроцедуры

&НаСервере
Процедура ОбновитьИтоги()
    РаботаСЗаказами.РассчитатьСумму(1, 1);
КонецПроцедуры
'''

# вид, имя, синоним, реквизиты, табличные части, прочее
OBJECTS = [
    {"t": "Catalog", "n": "Контрагенты", "s": "Контрагенты",
     "attrs": [("ИНН", "string"), ("ОсновнойДоговор", "CatalogRef.Договоры")]},
    {"t": "Catalog", "n": "Договоры", "s": "Договоры", "owners": ["Catalog.Контрагенты"], "attrs": []},
    {"t": "Catalog", "n": "Номенклатура", "s": "Номенклатура", "attrs": [("ВидЦены", "EnumRef.ВидыЦен")]},
    {"t": "Catalog", "n": "Склады", "s": "Склады", "attrs": []},
    {"t": "Enum", "n": "ВидыЦен", "s": "Виды цен", "values": ["Оптовая", "Розничная"]},
    {"t": "Document", "n": "ЗаказКлиента", "s": "Заказ клиента",
     "attrs": [("Контрагент", "CatalogRef.Контрагенты"), ("Склад", "CatalogRef.Склады")],
     "tabs": [("Товары", [("Номенклатура", "CatalogRef.Номенклатура"), ("Количество", "decimal")])],
     "records": ["AccumulationRegister.ТоварыНаСкладах"], "posting": True,
     "form": "ФормаДокумента"},
    {"t": "AccumulationRegister", "n": "ТоварыНаСкладах", "s": "Товары на складах",
     "dims": [("Склад", "CatalogRef.Склады"), ("Номенклатура", "CatalogRef.Номенклатура")],
     "res": [("Количество", "decimal")], "regtype": "Balance"},
    {"t": "InformationRegister", "n": "ЦеныНоменклатуры", "s": "Цены номенклатуры",
     "dims": [("Номенклатура", "CatalogRef.Номенклатура")], "res": [("Цена", "decimal")]},
    {"t": "Report", "n": "АнализПродаж", "s": "Анализ продаж", "attrs": [], "dcs": "ОсновнаяСхемаКомпоновкиДанных"},
]

FOLDERS = {"Catalog": "Catalogs", "Enum": "Enums", "Document": "Documents", "Report": "Reports",
           "AccumulationRegister": "AccumulationRegisters", "InformationRegister": "InformationRegisters",
           "CommonModule": "CommonModules", "EventSubscription": "EventSubscriptions", "Role": "Roles"}

MODULES = {"РаботаСЗаказами": M_ORDERS, "ОбщегоНазначения": M_COMMON}

FORM_EVENTS = [("OnOpen", "ПриОткрытии", None), ("OnChange", "СкладПриИзменении", "Склад")]

SUBSCRIPTIONS = [
    ("ПередЗаписьюЗаказа", "DocumentObject.ЗаказКлиента", "BeforeWrite", "РаботаСЗаказами.ПередЗаписьюЗаказа"),
    ("ПриЗаписиКонтрагента", "CatalogObject.Контрагенты", "OnWrite", "ОбщегоНазначения.ПриЗаписиКонтрагента"),
]

ROLES = {
    "Менеджер": {"Document.ЗаказКлиента": {"Read": True, "Update": True, "Delete": False},
                 "Catalog.Контрагенты": {"Read": True}},
    "Кладовщик": {"AccumulationRegister.ТоварыНаСкладах": {"Read": True}},
}

DCS = '''<?xml version="1.0" encoding="UTF-8"?>
<DataCompositionSchema xmlns="http://v8.1c.ru/8.1/data-composition-system/schema" xmlns:dcscom="http://v8.1c.ru/8.1/data-composition-system/common" xmlns:dcscor="http://v8.1c.ru/8.1/data-composition-system/core" xmlns:v8="http://v8.1c.ru/8.1/data/core" xmlns:xs="http://www.w3.org/2001/XMLSchema" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
  <dataSource><name>ИсточникДанных1</name><dataSourceType>Local</dataSourceType></dataSource>
  <dataSet xsi:type="DataSetQuery">
    <name>НаборПродажи</name>
    <field xsi:type="DataSetFieldField"><dataPath>Контрагент</dataPath><field>Контрагент</field></field>
    <field xsi:type="DataSetFieldField"><dataPath>Количество</dataPath><field>Количество</field></field>
    <dataSource>ИсточникДанных1</dataSource>
    <query>ВЫБРАТЬ
	ЗаказКлиента.Контрагент КАК Контрагент,
	ЗаказКлиента.Товары.Количество КАК Количество
ИЗ
	Документ.ЗаказКлиента КАК ЗаказКлиента</query>
  </dataSet>
  <totalField><dataPath>Количество</dataPath><expression>Сумма(Количество)</expression></totalField>
  <parameter><name>Период</name><valueType><v8:Type>xs:dateTime</v8:Type></valueType></parameter>
</DataCompositionSchema>
'''

NS_CFG = ('xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:cfg="http://v8.1c.ru/8.1/data/enterprise/current-config" '
          'xmlns:v8="http://v8.1c.ru/8.1/data/core" xmlns:xr="http://v8.1c.ru/8.3/xcf/readable" '
          'xmlns:xs="http://www.w3.org/2001/XMLSchema" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" version="2.17"')
NS_EDT = 'xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:core="http://g5.1c.ru/v8/dt/mcore" xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"'

def _uuid(seed: str) -> str:
    import hashlib
    h = hashlib.md5(seed.encode("utf-8")).hexdigest()
    return f"{h[:8]}-{h[8:12]}-{h[12:16]}-{h[16:20]}-{h[20:]}"


def _cfg_type(t: str) -> str:
    return {"string": "xs:string", "decimal": "xs:decimal"}.get(t, "cfg:" + t)


def _edt_type(t: str) -> str:
    return {"string": "String", "decimal": "Number"}.get(t, t)


def _cfg_syn(s: str) -> str:
    return f"<Synonym><v8:item><v8:lang>ru</v8:lang><v8:content>{s}</v8:content></v8:item></Synonym>"


def _cfg_field(tag: str, name: str, typ: str, seed: str) -> str:
    return (f'<{tag} uuid="{_uuid(seed + name)}"><Properties><Name>{name}</Name>{_cfg_syn(name)}'
            f"<Type><v8:Type>{_cfg_type(typ)}</v8:Type></Type></Properties></{tag}>")


def _edt_field(tag: str, name: str, typ: str, seed: str) -> str:
    return (f'  <{tag} uuid="{_uuid(seed + name)}">\n    <name>{name}</name>\n'
            f"    <synonym><key>ru</key><value>{name}</value></synonym>\n"
            f"    <type><types>{_edt_type(typ)}</types></type>\n  </{tag}>\n")


def bsl_cfg_files() -> dict[str, str]:
    files: dict[str, str] = {}
    children = []
    for o in OBJECTS:
        t, n = o["t"], o["n"]
        seed = f"{t}.{n}."
        children.append(f"<{t}>{n}</{t}>")
        props = f"<Name>{n}</Name>{_cfg_syn(o['s'])}"
        if o.get("owners"):
            props += "<Owners>" + "".join(f'<xr:Item xsi:type="xr:MDObjectRef">{x}</xr:Item>' for x in o["owners"]) + "</Owners>"
        if o.get("posting"):
            props += "<Posting>Allow</Posting>"
        if o.get("regtype"):
            props += f"<RegisterType>{o['regtype']}</RegisterType>"
        if o.get("records"):
            props += "<RegisterRecords>" + "".join(f'<xr:Item xsi:type="xr:MDObjectRef">{x}</xr:Item>' for x in o["records"]) + "</RegisterRecords>"
        if o.get("dcs"):
            props += f"<MainDataCompositionSchema>{t}.{n}.Template.{o['dcs']}</MainDataCompositionSchema>"
        kids = ""
        for tag, key in (("Attribute", "attrs"), ("Dimension", "dims"), ("Resource", "res")):
            for fname, ftype in o.get(key, []):
                kids += _cfg_field(tag, fname, ftype, seed + key)
        for v in o.get("values", []):
            kids += f'<EnumValue uuid="{_uuid(seed + v)}"><Properties><Name>{v}</Name>{_cfg_syn(v)}</Properties></EnumValue>'
        for tab, fields in o.get("tabs", []):
            inner = "".join(_cfg_field("Attribute", a, b, seed + tab) for a, b in fields)
            kids += (f'<TabularSection uuid="{_uuid(seed + tab)}"><Properties><Name>{tab}</Name>{_cfg_syn(tab)}</Properties>'
                     f"<ChildObjects>{inner}</ChildObjects></TabularSection>")
        if o.get("form"):
            kids += f"<Form>{o['form']}</Form>"
        if o.get("dcs"):
            kids += f"<Template>{o['dcs']}</Template>"
        files[f"{FOLDERS[t]}/{n}.xml"] = (
            f'<?xml version="1.0" encoding="UTF-8"?>\n<MetaDataObject {NS_CFG}>\n'
            f'<{t} uuid="{_uuid(seed)}"><Properties>{props}</Properties><ChildObjects>{kids}</ChildObjects></{t}>\n</MetaDataObject>\n')
        if o.get("form"):
            base = f"{FOLDERS[t]}/{n}/Forms/{o['form']}"
            files[base + ".xml"] = (
                f'<?xml version="1.0" encoding="UTF-8"?>\n<MetaDataObject {NS_CFG}>\n<Form uuid="{_uuid(seed + "form")}">'
                f"<Properties><Name>{o['form']}</Name><FormType>Managed</FormType></Properties></Form>\n</MetaDataObject>\n")
            top = "".join(f'<Event name="{e}">{h}</Event>' for e, h, el in FORM_EVENTS if el is None)
            items = "".join(f'<InputField name="{el}" id="1"><Events><Event name="{e}">{h}</Event></Events></InputField>'
                            for e, h, el in FORM_EVENTS if el)
            files[base + "/Ext/Form.xml"] = (
                '<?xml version="1.0" encoding="UTF-8"?>\n<Form xmlns="http://v8.1c.ru/8.3/xcf/logform">\n'
                f"<Events>{top}</Events><ChildItems>{items}</ChildItems>\n</Form>\n")
            files[base + "/Ext/Form/Module.bsl"] = M_ORDER_FORM
        if o.get("dcs"):
            base = f"{FOLDERS[t]}/{n}/Templates/{o['dcs']}"
            files[base + ".xml"] = (
                f'<?xml version="1.0" encoding="UTF-8"?>\n<MetaDataObject {NS_CFG}>\n<Template uuid="{_uuid(seed + "tpl")}">'
                f"<Properties><Name>{o['dcs']}</Name><TemplateType>DataCompositionSchema</TemplateType></Properties></Template>\n</MetaDataObject>\n")
            files[base + "/Ext/Template.xml"] = DCS
    for name, text in MODULES.items():
        children.append(f"<CommonModule>{name}</CommonModule>")
        files[f"CommonModules/{name}.xml"] = (
            f'<?xml version="1.0" encoding="UTF-8"?>\n<MetaDataObject {NS_CFG}>\n<CommonModule uuid="{_uuid(name)}">'
            f"<Properties><Name>{name}</Name>{_cfg_syn(name)}<Global>false</Global><Server>true</Server></Properties></CommonModule>\n</MetaDataObject>\n")
        files[f"CommonModules/{name}/Ext/Module.bsl"] = text
    for sub, source, event, handler in SUBSCRIPTIONS:
        children.append(f"<EventSubscription>{sub}</EventSubscription>")
        files[f"EventSubscriptions/{sub}.xml"] = (
            f'<?xml version="1.0" encoding="UTF-8"?>\n<MetaDataObject {NS_CFG}>\n<EventSubscription uuid="{_uuid("sub" + sub)}"><Properties>'
            f"<Name>{sub}</Name><Source><v8:Type>cfg:{source}</v8:Type></Source>"
            f"<Event>{event}</Event><Handler>CommonModule.{handler}</Handler>"
            "</Properties></EventSubscription>\n</MetaDataObject>\n")
    for role, objects in ROLES.items():
        children.append(f"<Role>{role}</Role>")
        files[f"Roles/{role}.xml"] = (
            f'<?xml version="1.0" encoding="UTF-8"?>\n<MetaDataObject {NS_CFG}>\n<Role uuid="{_uuid(role)}">'
            f"<Properties><Name>{role}</Name>{_cfg_syn(role)}</Properties></Role>\n</MetaDataObject>\n")
        files[f"Roles/{role}/Ext/Rights.xml"] = _rights(objects)
    files["Documents/ЗаказКлиента/Ext/ObjectModule.bsl"] = M_ORDER_OBJECT
    files["Documents/ЗаказКлиента/Ext/ManagerModule.bsl"] = M_ORDER_MANAGER
    files["Configuration.xml"] = (
        f'<?xml version="1.0" encoding="UTF-8"?>\n<MetaDataObject {NS_CFG}>\n<Configuration uuid="{_uuid("cfg")}">'
        f"<Properties><Name>{CFG_NAME}</Name><ScriptVariant>Russian</ScriptVariant></Properties>"
        f"<ChildObjects>{''.join(children)}</ChildObjects></Configuration>\n</MetaDataObject>\n")
    return files


def _rights(objects: dict) -> str:
    out = '<?xml version="1.0" encoding="UTF-8"?>\n<Rights xmlns="http://v8.1c.ru/8.2/roles" version="2.17">\n'
    for name, rights in objects.items():
        out += f"<object><name>{name}</name>"
        out += "".join(f"<right><name>{r}</name><value>{str(v).lower()}</value></right>" for r, v in rights.items())
        out += "</object>\n"
    return out + "</Rights>\n"


def bsl_edt_files() -> dict[str, str]:
    files: dict[str, str] = {}
    refs = []

    def mdo(kind: str, name: str, body: str, uuid_seed: str) -> str:
        return (f'<?xml version="1.0" encoding="UTF-8"?>\n<mdclass:{kind} {NS_EDT} uuid="{_uuid(uuid_seed)}">\n'
                f"  <name>{name}</name>\n{body}</mdclass:{kind}>\n")

    def syn(s: str) -> str:
        return f"  <synonym><key>ru</key><value>{s}</value></synonym>\n"

    plural = {"Catalog": "catalogs", "Enum": "enums", "Document": "documents", "Report": "reports",
              "AccumulationRegister": "accumulationRegisters", "InformationRegister": "informationRegisters",
              "CommonModule": "commonModules", "EventSubscription": "eventSubscriptions", "Role": "roles"}
    for o in OBJECTS:
        t, n = o["t"], o["n"]
        seed = f"{t}.{n}."
        refs.append(f"  <{plural[t]}>{t}.{n}</{plural[t]}>\n")
        body = syn(o["s"])
        for x in o.get("owners", []):
            body += f"  <owners>{x}</owners>\n"
        if o.get("posting"):
            body += "  <posting>Allow</posting>\n"
        if o.get("regtype"):
            body += f"  <registerType>{o['regtype']}</registerType>\n"
        for x in o.get("records", []):
            body += f"  <registerRecords>{x}</registerRecords>\n"
        if o.get("dcs"):
            body += f"  <mainDataCompositionSchema>{t}.{n}.Template.{o['dcs']}</mainDataCompositionSchema>\n"
        for tag, key in (("attributes", "attrs"), ("dimensions", "dims"), ("resources", "res")):
            for fname, ftype in o.get(key, []):
                body += _edt_field(tag, fname, ftype, seed + key)
        for v in o.get("values", []):
            body += f'  <enumValues uuid="{_uuid(seed + v)}"><name>{v}</name><synonym><key>ru</key><value>{v}</value></synonym></enumValues>\n'
        for tab, fields in o.get("tabs", []):
            inner = "".join(_edt_field("attributes", a, b, seed + tab) for a, b in fields)
            body += (f'  <tabularSections uuid="{_uuid(seed + tab)}">\n    <name>{tab}</name>\n'
                     f"    <synonym><key>ru</key><value>{tab}</value></synonym>\n{inner}  </tabularSections>\n")
        if o.get("form"):
            body += f'  <forms uuid="{_uuid(seed + "form")}"><name>{o["form"]}</name></forms>\n'
        if o.get("dcs"):
            body += (f'  <templates uuid="{_uuid(seed + "tpl")}"><name>{o["dcs"]}</name>'
                     "<templateType>DataCompositionSchema</templateType></templates>\n")
        files[f"src/{FOLDERS[t]}/{n}/{n}.mdo"] = mdo(t, n, body, seed)
        if o.get("form"):
            base = f"src/{FOLDERS[t]}/{n}/Forms/{o['form']}"
            items = "".join(
                f'  <items xsi:type="form:FormField"><name>{el}</name><id>1</id><handlers><event>{e}</event><name>{h}</name></handlers></items>\n'
                for e, h, el in FORM_EVENTS if el)
            top = "".join(f"  <handlers><event>{e}</event><name>{h}</name></handlers>\n" for e, h, el in FORM_EVENTS if el is None)
            files[base + "/Form.form"] = (
                '<?xml version="1.0" encoding="UTF-8"?>\n<form:Form xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" '
                f'xmlns:form="http://g5.1c.ru/v8/dt/form">\n{items}{top}</form:Form>\n')
            files[base + "/Module.bsl"] = M_ORDER_FORM
        if o.get("dcs"):
            files[f"src/{FOLDERS[t]}/{n}/Templates/{o['dcs']}/Template.dcs"] = DCS
    for name, text in MODULES.items():
        refs.append(f"  <commonModules>CommonModule.{name}</commonModules>\n")
        files[f"src/CommonModules/{name}/{name}.mdo"] = mdo("CommonModule", name, syn(name) + "  <server>true</server>\n", name)
        files[f"src/CommonModules/{name}/Module.bsl"] = text
    for sub, source, event, handler in SUBSCRIPTIONS:
        refs.append(f"  <eventSubscriptions>EventSubscription.{sub}</eventSubscriptions>\n")
        files[f"src/EventSubscriptions/{sub}/{sub}.mdo"] = mdo(
            "EventSubscription", sub,
            f"  <source><types>{source}</types></source>\n  <event>{event}</event>\n"
            f"  <handler>CommonModule.{handler}</handler>\n", "sub" + sub)
    for role, objects in ROLES.items():
        refs.append(f"  <roles>Role.{role}</roles>\n")
        files[f"src/Roles/{role}/{role}.mdo"] = mdo("Role", role, syn(role), role)
        files[f"src/Roles/{role}/Rights.rights"] = _rights(objects)
    files["src/Documents/ЗаказКлиента/ObjectModule.bsl"] = M_ORDER_OBJECT
    files["src/Documents/ЗаказКлиента/ManagerModule.bsl"] = M_ORDER_MANAGER
    files["src/Configuration/Configuration.mdo"] = mdo(
        "Configuration", CFG_NAME, "  <scriptVariant>Russian</scriptVariant>\n" + "".join(refs), "cfg")
    files[".project"] = '<?xml version="1.0" encoding="UTF-8"?>\n<projectDescription><name>edt</name></projectDescription>\n'
    files["DT-INF/PROJECT.PMF"] = "Manifest-Version: 1.0\nRuntime-Version: 8.3.24\n"
    return files


# ───────────────────────────── git: известная история ───────────────────────

def git_env() -> dict[str, str]:
    """Без GIT_DIR и прочего, что git передаёт из rebase -x и хуков: иначе эталон записался бы в чужой репозиторий."""
    return {**{k: v for k, v in os.environ.items() if not k.upper().startswith("GIT_")},
            "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_SYSTEM": os.devnull,
            "GIT_AUTHOR_NAME": "Scanner", "GIT_AUTHOR_EMAIL": "scanner@example.invalid",
            "GIT_COMMITTER_NAME": "Scanner", "GIT_COMMITTER_EMAIL": "scanner@example.invalid"}


# attributes и ignore из домашней папки git читает и без GIT_CONFIG_GLOBAL
GIT_SETTINGS = (("commit.gpgsign", "false"), ("core.autocrlf", "false"), ("core.attributesFile", ""), ("core.excludesFile", ""))


def make_git_repo(root: Path) -> None:
    """Четыре коммита с заранее известным содержимым."""
    root.mkdir(parents=True, exist_ok=True)
    env = git_env()

    def git(*args: str, date: str | None = None) -> str:
        e = dict(env)
        if date:
            e["GIT_AUTHOR_DATE"] = e["GIT_COMMITTER_DATE"] = date
        return subprocess.run(["git", "-C", str(root), *args], env=e, check=True, capture_output=True,
                              text=True, encoding="utf-8").stdout.strip()

    git("init", "-q", "-b", "main")
    for name, value in GIT_SETTINGS:
        git("config", name, value)

    def commit(message: str, date: str) -> None:
        git("add", "-A")
        git("commit", "-q", "-m", message, date=date)

    write(root / "app/main.py", "def first():\n    return 1\n")
    commit("первый коммит", "2024-01-10T12:00:00+00:00")
    write(root / "app/main.py", "def first():\n    return 2\n\n\ndef second():\n    return first()\n")
    commit("добавлена second", "2024-02-10T12:00:00+00:00")
    write(root / "app/util.py", "def helper():\n    return 0\n")
    commit("добавлен util", "2024-03-10T12:00:00+00:00")
    write(root / "app/util.py", "def helper():\n    return 5\n")
    write(root / "README.md", "# demo\n")
    commit("изменён util и README", "2024-04-10T12:00:00+00:00")


def make_git_bsl(root: Path) -> None:
    """Конфигурация 1С под git: во втором коммите меняется ОкруглитьСумму."""
    env = git_env()
    write_all(root, bsl_cfg_files())

    def git(*args: str) -> None:
        # Постоянная дата даёт одинаковые номера коммитов в каждом прогоне.
        env["GIT_AUTHOR_DATE"] = env["GIT_COMMITTER_DATE"] = "2024-05-20T12:00:00+0000"
        subprocess.run(["git", "-C", str(root), "-c", "core.quotepath=false", *args], env=env, check=True, capture_output=True)

    git("init", "-q", "-b", "main")
    for name, value in GIT_SETTINGS:
        git("config", name, value)
    git("add", "-A")
    git("commit", "-q", "-m", "исходная конфигурация")
    module = root / "CommonModules/РаботаСЗаказами/Ext/Module.bsl"
    write(module, M_ORDERS.replace("Окр(Сумма, 2)", "Окр(Сумма, 3)"))
    git("add", "-A")
    git("commit", "-q", "-m", "точность округления")


M_TRICKY = '''#Область Публичные

// Описание обхода.
Процедура ОбойтиСтроки(Знач Список, Уровень = 0) Экспорт
	Перем Итог;
	Итог = 0;
	Для Каждого Строка Из Список Цикл
		Попытка
			Если Уровень > 0 Тогда
				ОбщегоНазначения.СообщитьПользователю("в цикле // не комментарий");
			ИначеЕсли Уровень = 0 Тогда
				ВнутриПопытки(Строка);
			КонецЕсли;
		Исключение
			ВИсключении();
		КонецПопытки;
	КонецЦикла;
	Пока Итог < 3 Цикл
		ВПока();
		Итог = Итог + 1;
	КонецЦикла;
	// ОбщегоНазначения.СообщитьПользователю("закомментировано");
	ПослеЦикла();
КонецПроцедуры

#КонецОбласти

Процедура ВнутриПопытки(Строка)
	Текст = "Первая
	|Вторая; ФиктивныйВызов()
	|Третья";
КонецПроцедуры

Процедура ВИсключении() Возврат; КонецПроцедуры

Процедура ВПока()
КонецПроцедуры

Процедура ПослеЦикла()
	#Если Сервер Тогда
	ТолькоСервер();
	#Иначе
	ТолькоКлиент();
	#КонецЕсли
КонецПроцедуры

Function EnglishFunc(Value) Export
	Return Value + 1;
EndFunction

Асинх Процедура АсинхПроц() Экспорт
	Ждать ОбойтиСтроки(1);
КонецПроцедуры

Процедура ТолькоСервер()
	А = EnglishFunc(1);
	Б = Новый Структура("Ключ", EnglishFunc(2));
	В = ?(А > 1, EnglishFunc(3), 0);
	Если EnglishFunc(4) > 1 И Не EnglishFunc(5) = 2 Тогда
	КонецЕсли;
	Возврат;
КонецПроцедуры
'''
TRICKY_PATH = "CommonModules/Сложный/Ext/Module.bsl"


def tricky_files() -> dict[str, str]:
    """Обычная конфигурация + модуль с BOM/CRLF/препроцессором и общая форма."""
    files = bsl_cfg_files()
    files["CommonModules/Сложный.xml"] = files["CommonModules/ОбщегоНазначения.xml"].replace("ОбщегоНазначения", "Сложный")
    files[TRICKY_PATH] = "\ufeff" + M_TRICKY.replace("\n", "\r\n")
    form = "CommonForms/ФормаНастроек"
    files[form + ".xml"] = (
        f'<?xml version="1.0" encoding="UTF-8"?>\n<MetaDataObject {NS_CFG}>\n<CommonForm uuid="{_uuid("commonform")}">'
        "<Properties><Name>ФормаНастроек</Name><FormType>Managed</FormType></Properties></CommonForm>\n</MetaDataObject>\n")
    files[form + "/Ext/Form.xml"] = (
        '<?xml version="1.0" encoding="UTF-8"?>\n<Form xmlns="http://v8.1c.ru/8.3/xcf/logform">\n'
        '<Events><Event name="OnOpen">ОткрытьНастройки</Event></Events>\n</Form>\n')
    files[form + "/Ext/Form/Module.bsl"] = "&НаКлиенте\nПроцедура ОткрытьНастройки(Отказ)\nКонецПроцедуры\n"
    files["Configuration.xml"] = files["Configuration.xml"].replace(
        "<CommonModule>РаботаСЗаказами</CommonModule>",
        "<CommonModule>РаботаСЗаказами</CommonModule><CommonModule>Сложный</CommonModule><CommonForm>ФормаНастроек</CommonForm>"
        "<EventSubscription>ЛюбойДокумент</EventSubscription>")
    # Подписка на все документы сразу: источник совпадает не по имени, а по виду типа.
    files["EventSubscriptions/ЛюбойДокумент.xml"] = files["EventSubscriptions/ПередЗаписьюЗаказа.xml"].replace(
        "<Name>ПередЗаписьюЗаказа<", "<Name>ЛюбойДокумент<").replace("<v8:Type>cfg:DocumentObject.ЗаказКлиента</v8:Type>", "<v8:TypeSet>cfg:DocumentObject</v8:TypeSet>").replace(
        _uuid("subПередЗаписьюЗаказа"), _uuid("subЛюбойДокумент"))
    return files


def write(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(text.encode("utf-8"))


def write_all(root: Path, files: dict[str, str]) -> None:
    for rel, text in files.items():
        write(root / rel, text)
