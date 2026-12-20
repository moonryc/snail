//! Bounded, whole-string pattern grammar used only for generated inputs.
use crate::error::Error;
use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct Atom {
    pub chars: Vec<char>,
    pub min: usize,
    pub max: usize,
}
pub type Pattern = Vec<Vec<Atom>>;

pub fn compile(text: &str) -> Result<Pattern, Error> {
    let bad = || {
        Error::invalid(
            "unsupported string pattern: use literals, classes, ?, *, +, {m,n} and top-level alternation (repeats <=256)",
        )
    };
    if text.len() > 256 {
        return Err(bad());
    }
    let chars: Vec<_> = text.chars().collect();
    let mut i = 0;
    let mut result = vec![vec![]];
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        if c == '|' {
            result.push(vec![]);
            continue;
        }
        let values = if c == '[' {
            let mut values = vec![];
            while i < chars.len() && chars[i] != ']' {
                let first = chars[i];
                i += 1;
                if !first.is_ascii_alphanumeric() {
                    return Err(bad());
                }
                if chars.get(i) == Some(&'-') {
                    i += 1;
                    let last = *chars.get(i).ok_or_else(bad)?;
                    i += 1;
                    if !last.is_ascii_alphanumeric()
                        || first > last
                        || first.is_ascii_digit() != last.is_ascii_digit()
                        || first.is_ascii_lowercase() != last.is_ascii_lowercase()
                    {
                        return Err(bad());
                    }
                    values.extend((first as u8..=last as u8).map(char::from));
                } else {
                    values.push(first);
                }
            }
            if values.is_empty() || chars.get(i) != Some(&']') {
                return Err(bad());
            }
            i += 1;
            values.sort_unstable();
            values.dedup();
            values
        } else if c == '\\' {
            let literal = *chars.get(i).ok_or_else(bad)?;
            i += 1;
            if !"\\[]?*+{}|().^$".contains(literal) {
                return Err(bad());
            }
            vec![literal]
        } else {
            if "?*+{}]().^$".contains(c) {
                return Err(bad());
            }
            vec![c]
        };
        let (min, max) = match chars.get(i) {
            Some('?') => {
                i += 1;
                (0, 1)
            }
            Some('*') => {
                i += 1;
                (0, 256)
            }
            Some('+') => {
                i += 1;
                (1, 256)
            }
            Some('{') => {
                i += 1;
                let start = i;
                while chars.get(i).is_some_and(char::is_ascii_digit) {
                    i += 1;
                }
                let lo: usize = chars[start..i]
                    .iter()
                    .collect::<String>()
                    .parse()
                    .map_err(|_| bad())?;
                if chars.get(i) != Some(&',') {
                    return Err(bad());
                }
                i += 1;
                let start = i;
                while chars.get(i).is_some_and(char::is_ascii_digit) {
                    i += 1;
                }
                let hi: usize = chars[start..i]
                    .iter()
                    .collect::<String>()
                    .parse()
                    .map_err(|_| bad())?;
                if chars.get(i) != Some(&'}') || hi > 256 || lo > hi {
                    return Err(bad());
                }
                i += 1;
                (lo, hi)
            }
            _ => (1, 1),
        };
        result.last_mut().unwrap().push(Atom {
            chars: values,
            min,
            max,
        });
    }
    if result.len() > 64
        || result
            .iter()
            .any(|a| a.iter().map(|a| a.max).sum::<usize>() > 4096)
    {
        return Err(bad());
    }
    Ok(result)
}

pub fn matches(pattern: &Pattern, sample: &str) -> bool {
    let text: Vec<_> = sample.chars().collect();
    pattern.iter().any(|branch| {
        let min: usize = branch.iter().map(|a| a.min).sum();
        let max: usize = branch.iter().map(|a| a.max).sum();
        if text.len() < min || text.len() > max {
            return false;
        }
        let mut positions = vec![false; text.len() + 1];
        positions[0] = true;
        // Interval NFA simulation: each atom's bounded repetition accepts a
        // window of predecessor states inside one contiguous matching run.
        // Prefix counts answer reachability in O(1); scan once per atom,
        // rather than exploring every start/repetition pair. This is linear
        // in input length times pattern atoms, independent of ambiguity.
        for atom in branch {
            let mut prefix = vec![0usize; text.len() + 2];
            for (i, reachable) in positions.iter().enumerate() {
                prefix[i + 1] = prefix[i] + usize::from(*reachable);
            }
            let mut next = vec![false; text.len() + 1];
            let mut run_start = 0;
            for end in 0..=text.len() {
                if end > 0 && !atom.chars.contains(&text[end - 1]) {
                    run_start = end;
                }
                if end < atom.min {
                    continue;
                }
                let lower = end.saturating_sub(atom.max).max(run_start);
                let upper = end - atom.min;
                next[end] = lower <= upper && prefix[upper + 1] > prefix[lower];
            }
            positions = next;
        }
        positions[text.len()]
    })
}

pub fn plans(
    types: &Option<Vec<crate::manifest::TypeDescription>>,
) -> std::collections::BTreeMap<String, Pattern> {
    use crate::manifest::TypeDescription as T;
    fn visit(t: &T, out: &mut std::collections::BTreeMap<String, Pattern>) {
        match t {
            T::String {
                pattern: Some(p), ..
            } => {
                out.insert(p.clone(), compile(p).expect("validated pattern"));
            }
            T::Array { items, .. } | T::Nullable { of: items } | T::Optional { of: items } => {
                visit(items, out)
            }
            T::Object { fields } => {
                for t in fields.values() {
                    visit(t, out);
                }
            }
            _ => (),
        }
    }
    let mut out = std::collections::BTreeMap::new();
    for t in types.iter().flatten() {
        visit(t, &mut out);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ambiguous_sample_validation_is_linear_and_bounded() {
        let pattern = compile(&"a*".repeat(16)).unwrap();
        let sample = "a".repeat(4096);
        let start = std::time::Instant::now();
        for _ in 0..64 {
            assert!(matches(&pattern, &sample));
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(1),
            "{:?}",
            start.elapsed()
        );
    }
    #[test]
    fn interval_nfa_agrees_with_exhaustive_small_reference() {
        fn reference(p: &Pattern, text: &[char]) -> bool {
            p.iter().any(|branch| {
                let mut positions = vec![0usize];
                for atom in branch {
                    let mut next = Vec::new();
                    for start in positions {
                        if atom.min == 0 {
                            next.push(start);
                        }
                        for n in 1..=atom.max.min(text.len() - start) {
                            if !atom.chars.contains(&text[start + n - 1]) {
                                break;
                            }
                            if n >= atom.min {
                                next.push(start + n);
                            }
                        }
                    }
                    next.sort_unstable();
                    next.dedup();
                    positions = next;
                }
                positions.contains(&text.len())
            })
        }
        for source in [
            "",
            "a*",
            "a*a*",
            "a?b*",
            "[ab]{1,3}a?",
            "a*b+a*|b?",
            "a{0,0}b*",
            "ab|ba|",
        ] {
            let p = compile(source).unwrap();
            for len in 0..=7 {
                for bits in 0..(1 << len) {
                    let sample: String = (0..len)
                        .map(|i| if bits & (1 << i) == 0 { 'a' } else { 'b' })
                        .collect();
                    let text: Vec<_> = sample.chars().collect();
                    assert_eq!(
                        matches(&p, &sample),
                        reference(&p, &text),
                        "{source}: {sample}"
                    );
                }
            }
        }
    }
    #[test]
    fn grammar_is_bounded_and_samples_match_whole_strings() {
        let p = compile("[a-z0-9]{1,8}|雪+!?x*y?").unwrap();
        for s in ["a1", "雪", "雪雪!xxxy"] {
            assert!(matches(&p, s));
        }
        for s in ["", "A", "x!z", "aa\na"] {
            assert!(!matches(&p, s));
        }
        for s in [
            "(a)", "a{2}", "a{3,2}", "a{0,257}", "[z-a]", "[^a]", "a$", "\\d", "a**", "[a-z",
        ] {
            assert!(compile(s).is_err(), "{s}");
        }
    }
}
