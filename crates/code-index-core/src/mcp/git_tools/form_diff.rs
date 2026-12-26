//! Разница текста модуля обычной формы 1С. Модуль лежит внутри `Form.bin`, для git это
//! двоичный файл, и построчной разницы он не даёт.

use std::collections::HashMap;
use std::ops::Range;

/// Изменённые отрезки строк: `(старые, новые)`, номера с нуля.
pub(super) fn changed_ranges(old: &[&str], new: &[&str]) -> Vec<(Range<usize>, Range<usize>)> {
    let mut out = Vec::new();
    walk(old, new, 0..old.len(), 0..new.len(), &mut out);
    out
}

fn walk(
    old: &[&str],
    new: &[&str],
    mut a: Range<usize>,
    mut b: Range<usize>,
    out: &mut Vec<(Range<usize>, Range<usize>)>,
) {
    while !a.is_empty() && !b.is_empty() && old[a.start] == new[b.start] {
        a.start += 1;
        b.start += 1;
    }
    if a.is_empty() || b.is_empty() {
        if a.len() + b.len() > 0 {
            out.push((a, b));
        }
        return;
    }
    let mut anchors = anchors(old, new, a.clone(), b.clone());
    if anchors.is_empty() && a.len().saturating_mul(b.len()) <= SMALL {
        anchors = common(&old[a.clone()], &new[b.clone()])
            .into_iter()
            .map(|(i, j)| (a.start + i, b.start + j))
            .collect();
    }
    if anchors.is_empty() {
        // Хвост отбрасывается только здесь: раньше он забрал бы `КонецПроцедуры` у
        // изменённой процедуры и отдал её строки соседней.
        while !a.is_empty() && !b.is_empty() && old[a.end - 1] == new[b.end - 1] {
            a.end -= 1;
            b.end -= 1;
        }
        out.push((a, b));
        return;
    }
    // Между опорными строками каждая часть сравнивается отдельно.
    for (i, j) in anchors.into_iter().chain([(a.end, b.end)]) {
        walk(old, new, a.start..i, b.start..j, out);
        a.start = (i + 1).min(a.end);
        b.start = (j + 1).min(b.end);
    }
}

/// Отрезок, на котором точное сравнение ещё дёшево: произведение числа строк.
const SMALL: usize = 250_000;

/// Наибольшая общая последовательность строк. Нужна там, где все строки повторяются
/// (`КонецПроцедуры`, пустые): иначе изменение строки и новая процедура за ней слились бы.
fn common(old: &[&str], new: &[&str]) -> Vec<(usize, usize)> {
    let width = new.len() + 1;
    let mut length = vec![0u32; (old.len() + 1) * width];
    for i in (0..old.len()).rev() {
        for j in (0..new.len()).rev() {
            length[i * width + j] = if old[i] == new[j] {
                length[(i + 1) * width + j + 1] + 1
            } else {
                length[(i + 1) * width + j].max(length[i * width + j + 1])
            };
        }
    }
    let (mut i, mut j, mut out) = (0, 0, Vec::new());
    while i < old.len() && j < new.len() {
        if old[i] == new[j] {
            out.push((i, j));
            i += 1;
            j += 1;
        } else if length[(i + 1) * width + j] >= length[i * width + j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    out
}

/// Строки, которые встречаются по одному разу с обеих сторон, — самая длинная цепочка,
/// где порядок одинаков.
fn anchors(old: &[&str], new: &[&str], a: Range<usize>, b: Range<usize>) -> Vec<(usize, usize)> {
    let once = |lines: &[&str], range: Range<usize>| {
        let mut seen: HashMap<String, Option<usize>> = HashMap::new();
        for i in range {
            seen.entry(lines[i].to_owned())
                .and_modify(|at| *at = None)
                .or_insert(Some(i));
        }
        seen
    };
    let right = once(new, b);
    let mut pairs: Vec<(usize, usize)> = once(old, a)
        .into_iter()
        .filter_map(|(line, i)| Some((i?, (*right.get(&line)?)?)))
        .collect();
    pairs.sort_unstable();
    // Наибольшая возрастающая последовательность по номеру справа.
    let mut tails: Vec<usize> = Vec::new();
    let mut previous = vec![None; pairs.len()];
    for (k, &(_, j)) in pairs.iter().enumerate() {
        let at = tails.partition_point(|&t| pairs[t].1 < j);
        previous[k] = at.checked_sub(1).map(|p| tails[p]);
        if at == tails.len() {
            tails.push(k);
        } else {
            tails[at] = k;
        }
    }
    let mut chain = Vec::new();
    let mut at = tails.last().copied();
    while let Some(k) = at {
        chain.push(pairs[k]);
        at = previous[k];
    }
    chain.reverse();
    chain
}

/// Разница в виде `diff -U<context>` без заголовка файлов: текст, добавлено, удалено.
pub(super) fn unified(old: &str, new: &str, context: usize) -> (String, usize, usize) {
    let (a, b): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    let ranges = changed_ranges(&a, &b);
    let mut out = String::new();
    let mut from = 0;
    while from < ranges.len() {
        // Соседние отрезки, чей контекст смыкается, идут одним куском.
        let mut to = from;
        while to + 1 < ranges.len() && ranges[to + 1].0.start - ranges[to].0.end <= context * 2 {
            to += 1;
        }
        let (first, last) = (&ranges[from], &ranges[to]);
        let lead = context.min(first.0.start);
        let tail = context.min(a.len() - last.0.end);
        let (a0, b0) = (first.0.start - lead, first.1.start - lead);
        let (a_len, b_len) = (last.0.end + tail - a0, last.1.end + tail - b0);
        let start = |at: usize, len: usize| if len == 0 { at } else { at + 1 };
        out.push_str(&format!(
            "@@ -{},{a_len} +{},{b_len} @@\n",
            start(a0, a_len),
            start(b0, b_len)
        ));
        let mut line = |mark: char, text: &str| {
            out.push(mark);
            out.push_str(text);
            out.push('\n');
        };
        let mut at = a0;
        for (gone, came) in &ranges[from..=to] {
            a[at..gone.start].iter().for_each(|text| line(' ', text));
            a[gone.clone()].iter().for_each(|text| line('-', text));
            b[came.clone()].iter().for_each(|text| line('+', text));
            at = gone.end;
        }
        a[at..at + tail].iter().for_each(|text| line(' ', text));
        from = to + 1;
    }
    let added = ranges.iter().map(|(_, new)| new.len()).sum();
    let deleted = ranges.iter().map(|(old, _)| old.len()).sum();
    (out, added, deleted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unified_diff_names_changed_lines_only() {
        let old = "а\nб\nв\nг\nд\nе\nж\nз\nи\nк";
        let new = "а\nБ\nв\nг\nд\nе\nж\nз\nи\nк\nл";
        let (patch, added, deleted) = unified(old, new, 1);
        assert_eq!((added, deleted), (2, 1));
        assert_eq!(
            patch,
            "@@ -1,3 +1,3 @@\n а\n-б\n+Б\n в\n@@ -10,1 +10,2 @@\n к\n+л\n"
        );
        assert_eq!(unified(old, old, 3), (String::new(), 0, 0));
        assert_eq!(unified("", "а", 3).0, "@@ -0,0 +1,1 @@\n+а\n");
    }

    /// Правка строки и новая процедура за ней — два изменения, хотя между ними только
    /// повторяющиеся строки.
    #[test]
    fn neighbour_procedures_are_not_merged() {
        let old = ["П В()", "б", "Конец", "", "П Т()", "в", "Конец"];
        let new = [
            "П В()",
            "б2",
            "Конец",
            "",
            "П Н()",
            "г",
            "Конец",
            "",
            "П Т()",
            "в",
            "Конец",
        ];
        assert_eq!(changed_ranges(&old, &new), [(1..2, 1..2), (4..4, 4..8)]);
    }

    /// Применённые отрезки обязаны давать новый текст, как бы строки ни повторялись.
    #[test]
    fn ranges_rebuild_the_new_text() {
        let mut seed = 7u32;
        let mut next = |limit: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 16) % limit
        };
        for _ in 0..500 {
            let mut text =
                |len: u32| -> Vec<String> { (0..len).map(|_| next(9).to_string()).collect() };
            let (old, new) = (text(17), text(14));
            let old: Vec<&str> = old.iter().map(String::as_str).collect();
            let new: Vec<&str> = new.iter().map(String::as_str).collect();
            let (mut built, mut at) = (Vec::new(), 0);
            for (gone, came) in changed_ranges(&old, &new) {
                assert!(gone.start >= at);
                built.extend_from_slice(&old[at..gone.start]);
                built.extend_from_slice(&new[came]);
                at = gone.end;
            }
            built.extend_from_slice(&old[at..]);
            assert_eq!(built, new);
        }
    }
}
