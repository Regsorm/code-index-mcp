"""Каверзные конструкции языков: на них ломаются разборщики.

Каждая запись — файл и список ожиданий. Виды ожиданий:
  call   (кто, кого)       — вызов обязан быть в таблице calls
  nocall (кто, кого)       — такого вызова в коде нет, в индексе быть не должно
  func   имя               — функция обязана быть в functions
  nofunc имя               — функции с таким именем в коде нет
  class  имя               — тип обязан быть в classes
  bases  (тип, [слова])    — базовые типы обязаны быть в classes.bases
  nobase (тип, слово)      — этого слова в classes.bases быть не должно
  args   (функция, слово)  — сигнатура обязана содержать слово
  import (модуль)          — запись imports, где module равен строке из кода
  async  имя               — признак is_async
"""

HARD = [
    ("python", "h/deco.py", '''import functools
from .pkg.mod import (first_name as renamed, second_name)


@functools.lru_cache(maxsize=None)
def decorated_py(x):
    # text_call(1)
    return outer_py(lambda y: inner_py(y))


async def async_py(x, *args, key: int = 3, **kw) -> dict[str, int]:
    return {"k": inner_py(x)}


def outer_py(fn):
    def nested_py():
        return inner_py(1)
    return nested_py()


def inner_py(v): return v


class DecoPy:
    @staticmethod
    def stat_py(): return inner_py(2)

    @property
    def prop_py(self):
        return self.stat_py()
''', [
        ("func", "decorated_py", "функция под декоратором"),
        ("func", "nested_py", "вложенная функция"),
        ("async", "async_py", "признак async"),
        ("args", ("async_py", "key: int = 3"), "сигнатура с аннотациями"),
        ("call", ("decorated_py", "outer_py"), "вызов под декоратором"),
        ("call", ("decorated_py", "inner_py"), "вызов внутри lambda"),
        ("call", ("stat_py", "inner_py"), "однострочный метод"),
        ("nocall", ("decorated_py", "text_call"), "вызов в комментарии"),
        ("import", "functools", "import"),
        ("import", ".pkg.mod", "относительный from-import"),
    ]),
    ("javascript", "h/mod.js", '''const fs = require("fs");
export const arrowJs = (a, b) => helperJs(a);
function helperJs(x) { return x; }
class SvcJs {
  saveJs(item, flag) { return helperJs(item); }
  static async loadJs(id) { await helperJs(id); }
}
const objJs = { methodJs(a) { return helperJs(a); }, propJs: function (z) { return helperJs(z); } };
async function* genJs() { yield helperJs(1); }
''', [
        ("func", "arrowJs", "стрелочная функция"),
        ("func", "saveJs", "метод класса"),
        ("args", ("saveJs", "item"), "параметры метода класса"),
        ("call", ("saveJs", "helperJs"), "вызов в методе класса"),
        ("call", ("arrowJs", "helperJs"), "вызов в стрелочной функции"),
        ("call", ("genJs", "helperJs"), "вызов в генераторе"),
        ("import", "fs", "require"),
    ]),
    ("typescript", "h/iface.ts", '''export interface ShapeTs extends BaseShapeTs { areaTs(): number }
export enum ColorTs { Red, Green }
export type AliasTs = string | number;
export class ImplTs extends BaseTs2 implements ShapeTs {
  areaTs(): number { return this.computeTs(2); }
  computeTs(n: number): number { return helperTs(n); }
  private fieldTs = (n: number): number => helperTs(n);
}
export const arrowTs = async (a: number) => { return helperTs(a); };
export const exprTs = function (n: number) { return helperTs(n); };
export const shortTs = (n: number) => helperTs(n);
export function helperTs(n: number): number { return n; }
''', [
        ("class", "ShapeTs", "интерфейс"),
        ("class", "ColorTs", "enum"),
        ("class", "ImplTs", "класс"),
        ("bases", ("ImplTs", ["BaseTs2", "ShapeTs"]), "extends и implements класса"),
        ("bases", ("ShapeTs", ["BaseShapeTs"]), "extends интерфейса"),
        ("func", "arrowTs", "стрелочная функция"),
        ("func", "exprTs", "const f = function () {}"),
        ("func", "fieldTs", "поле класса со стрелочной функцией"),
        ("call", ("computeTs", "helperTs"), "вызов в методе"),
        ("call", ("arrowTs", "helperTs"), "вызов в блоке стрелочной функции"),
        ("call", ("shortTs", "helperTs"), "вызов в короткой стрелочной функции"),
    ]),
    ("java", "h/Iface.java", '''package a.b;
import static java.lang.Math.max;
import java.util.*;
public interface IfaceJava extends FirstJava, SecondJava { int goJava(int a); }
class ImplJava extends ParentJava<String> implements IfaceJava, Runnable {
  public ImplJava() { super(); initJava(); }
  @Override public int goJava(int a) { return max(a, helperJava()); }
  private int helperJava() { return 1; }
  private void initJava() {}
  public void run() { new ImplJava().goJava(1); this.helperJava(); }
}
enum KindJava { A, B }
record PointJava(int x, int y) {}
''', [
        ("class", "IfaceJava", "интерфейс"),
        ("class", "KindJava", "enum"),
        ("class", "PointJava", "record"),
        ("bases", ("ImplJava", ["ParentJava", "IfaceJava", "Runnable"]), "extends и implements класса"),
        ("nobase", ("ImplJava", "extends extends"), "слово extends без повтора"),
        ("bases", ("IfaceJava", ["FirstJava", "SecondJava"]), "extends интерфейса"),
        ("call", ("goJava", "helperJava"), "вызов в аргументе"),
        ("call", ("run", "helperJava"), "вызов через this"),
    ]),
    ("rust", "h/more.rs", '''use crate::parts::{PartOne, PartTwo as Second};
pub trait ShapeRs { fn area_rs(&self) -> i32; fn twice_rs(&self) -> i32 { self.area_rs() * 2 } }
pub enum KindRs { A, B }
pub struct BoxRs;
impl ShapeRs for BoxRs { fn area_rs(&self) -> i32 { helper_rs(1) } }
fn helper_rs<T: Into<i32>>(n: T) -> i32 { let v: Vec<i32> = vec![in_macro_rs(1)]; v.iter().map(|x| closure_rs(*x)).sum() }
fn in_macro_rs(n: i32) -> i32 { match n { 0 => arm_rs(), _ => n } }
fn closure_rs(n: i32) -> i32 { n }
fn arm_rs() -> i32 { 0 }
static TABLE_RS: i32 = static_init_rs();
const fn static_init_rs() -> i32 { 1 }
''', [
        ("class", "ShapeRs", "trait"),
        ("class", "KindRs", "enum"),
        ("call", ("area_rs", "helper_rs"), "вызов в impl трейта"),
        ("call", ("helper_rs", "closure_rs"), "вызов в замыкании"),
        ("call", ("in_macro_rs", "arm_rs"), "вызов в ветке match"),
        ("call", ("helper_rs", "in_macro_rs"), "вызов внутри макроса vec!"),
    ]),
    ("go", "h/iface.go", '''package sample
import (
	"strings"
	alias "github.com/acme/tools/v2"
)
type ShapeGo interface { AreaGo() int }
type SquareGo struct { Side int }
func (s SquareGo) AreaGo() int { return s.Side * helper_go(s.Side) }
func helper_go(n int) int { x := inner_go(n); return x + strings.Count("a", "a") }
func inner_go(n int) int { return alias.Do(n) }
func generic_go[T any](v T) T { return v }
var tableGo = pkg_init_go()
func pkg_init_go() int { return 1 }
''', [
        ("class", "ShapeGo", "interface"),
        ("class", "SquareGo", "struct"),
        ("func", "generic_go", "обобщённая функция"),
        ("call", ("AreaGo", "helper_go"), "вызов в выражении return"),
        ("call", ("helper_go", "inner_go"), "вызов справа от :="),
        ("import", "strings", "импорт стандартного пакета"),
        ("import", "github.com/acme/tools/v2", "импорт с псевдонимом"),
    ]),
    ("cpp", "h/tmpl.cpp", '''#include "local.hpp"
#include <map>
namespace ns {
class DerivedCpp : public BaseA, private BaseB { public: int sizeCpp() const; };
template <typename T> class VecCpp : public BaseA { public: int lenCpp() const; };
template <typename T> int VecCpp<T>::lenCpp() const { return count_cpp(); }
int DerivedCpp::sizeCpp() const { return ns::count_cpp(); }
enum class KindCpp { A, B };
int count_cpp() { return tmpl_cpp<int>(); }
template <typename T> int tmpl_cpp() { return 1; }
}
''', [
        ("class", "KindCpp", "enum class"),
        ("bases", ("DerivedCpp", ["BaseA", "BaseB"]), "базовые классы"),
        ("func", "sizeCpp", "метод, определённый вне класса"),
        ("func", "lenCpp", "метод шаблонного класса вне класса"),
        ("nofunc", "VecCpp", "имя класса вместо имени метода"),
        ("call", ("sizeCpp", "count_cpp"), "вызов через пространство имён"),
        ("call", ("count_cpp", "tmpl_cpp"), "вызов шаблонной функции"),
        ("import", "local.hpp", "#include \"…\""),
        ("import", "map", "#include <…>"),
    ]),
    ("c", "h/macro.c", '''#define EMPTY_C\x20
#include "after_define.h"
#include <string.h>
static int inner_c(int v) { return v; }
int outer_c(int v) { if (inner_c(v)) return inner_c(v + 1); return 0; }
typedef struct { int a; } PairC;
''', [
        ("import", "after_define.h", "#include после #define с пробелом в конце"),
        ("import", "string.h", "#include <…>"),
        ("call", ("outer_c", "inner_c"), "вызов в условии"),
    ]),
    ("csharp", "h/Gen.cs", '''using System.Threading.Tasks;
namespace A.B;
public record PersonCs(string Name);
public interface IShapeCs : IBaseCs { int AreaCs(); }
public partial class SquareCs<T> : ShapeCs<T>, IShapeCs where T : class {
  public int AreaCs() => ComputeCs(2);
  private int ComputeCs(int n) => n * n;
  public async Task<int> RunAsyncCs() { return await Task.FromResult(ComputeCs(1)); }
}
''', [
        ("class", "PersonCs", "record"),
        ("class", "IShapeCs", "интерфейс"),
        ("bases", ("SquareCs", ["ShapeCs", "IShapeCs"]), "базовые типы"),
        ("call", ("AreaCs", "ComputeCs"), "вызов в теле-выражении"),
        ("call", ("RunAsyncCs", "ComputeCs"), "вызов под await"),
        ("async", "RunAsyncCs", "признак async"),
    ]),
    ("ruby", "h/more.rb", '''module HelpersRb
  def self.build_rb(x)
    inner_rb(x)
  end
end

class ItemRb < ParentRb
  attr_reader :name

  def title_rb
    HelpersRb.build_rb(name)
  end
end

def inner_rb(x) = x
''', [
        ("class", "HelpersRb", "module"),
        ("bases", ("ItemRb", ["ParentRb"]), "базовый класс"),
        ("func", "build_rb", "def self.метод"),
        ("call", ("build_rb", "inner_rb"), "вызов в методе модуля"),
        ("call", ("title_rb", "build_rb"), "вызов метода модуля"),
    ]),
    ("php", "h/more.php", '''<?php
namespace App\\Service;
use App\\Base\\{OnePhp, TwoPhp};
interface ShapePhp extends BaseShapePhp { public function areaPhp(): int; }
trait LogPhp { public function logPhp($m) { return inner_php($m); } }
final class ItemPhp extends ParentPhp implements ShapePhp {
    use LogPhp;
    public static function makePhp(): self { return new self(); }
    public function areaPhp(): int { $f = fn($x) => inner_php($x); if (!$f) { exit(); } return self::sidePhp() * 2; }
    private static function sidePhp(): int { return 1; }
}
function inner_php($v) { return $v; }
''', [
        ("class", "ShapePhp", "интерфейс"),
        ("class", "LogPhp", "trait"),
        ("bases", ("ItemPhp", ["ParentPhp", "ShapePhp"]), "extends и implements"),
        ("call", ("logPhp", "inner_php"), "вызов в trait"),
        ("call", ("areaPhp", "sidePhp"), "вызов через self::"),
        ("nocall", ("areaPhp", "exit"), "exit() — не вызов функции"),
    ]),
    ("swift", "h/more.swift", '''protocol ShapeSwift: BaseShapeSwift { func areaSwift() -> Int }
struct BoxSwift: ShapeSwift {
    let side: Int
    func areaSwift() -> Int { return side + helper_swift(side) }
    func flagSwift() -> Bool { return !check_swift(side) }
}
enum KindSwift { case a, b }
func helper_swift(_ n: Int) -> Int { return n }
func check_swift(_ n: Int) -> Bool { return n > 0 }
func dictSwift() -> [String: Int] { return ["a": 1] }
''', [
        ("class", "ShapeSwift", "protocol"),
        ("class", "KindSwift", "enum"),
        ("bases", ("BoxSwift", ["ShapeSwift"]), "протокол структуры"),
        ("call", ("areaSwift", "helper_swift"), "вызов в сумме"),
        ("call", ("flagSwift", "check_swift"), "вызов под отрицанием"),
    ]),
]


def hard_files() -> dict[str, str]:
    files = {path: text for _lang, path, text, _checks in HARD}
    # Файл не в UTF-8: содержимое должно либо читаться, либо помечаться.
    return files


CP1251_PATH = "h/cp1251.py"
CP1251_BYTES = 'def cp_func():\n    return "Привет мир"\n'.encode("cp1251")
