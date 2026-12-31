//! What `declare -p` of bash prints.

use std::collections::BTreeMap;

use crate::{Error, Result, Variable};

/// The variables that bash sets by itself, or that describe one process.
const INTERNAL: [&str; 17] = [
    "DIRSTACK",
    "EPOCHREALTIME",
    "EPOCHSECONDS",
    "EUID",
    "FUNCNAME",
    "GROUPS",
    "HISTCMD",
    "HOSTNAME",
    "OLDPWD",
    "PIPESTATUS",
    "PWD",
    "RANDOM",
    "SECONDS",
    "SHLVL",
    "SRANDOM",
    "_",
    "BASH",
];

/// The variables that are texts with a value, lists or tables, but not those that belong to bash. Integers, references and
/// constants are left out.
pub(crate) fn variables(text: &str) -> Result<BTreeMap<String, Variable>> {
    let mut variables = BTreeMap::new();
    let mut reader = Reader(text);
    while let Some(rest) = reader.0.strip_prefix("declare ") {
        let (attributes, rest) = rest.split_once(' ').ok_or(Error::Environment)?;
        let end = rest.find(['=', '\n']).ok_or(Error::Environment)?;
        let (name, rest) = rest.split_at(end);
        reader.0 = rest;
        // A list or a table without a value has its kind, and no elements.
        let mut value =
            ["-a", "-A"].contains(&attributes).then(|| Variable::Table(BTreeMap::new()));
        if reader.skip("=") {
            value = Some(if reader.skip("(") {
                reader.elements()?
            } else {
                Variable::Text { value: reader.word()?, is_exported: attributes == "-x" }
            });
        }
        if !reader.skip("\n") {
            return Err(Error::Environment);
        }
        let is_table = attributes == "-A";
        let value = value.map(|value| match value {
            Variable::Table(table) if !is_table => Variable::List(in_order(table)),
            value => value,
        });
        let is_internal = INTERNAL.contains(&name)
            || ["BASH_", "COMP_", "nyx_"].iter().any(|prefix| name.starts_with(prefix));
        if let Some(value) = value
            && !is_internal
            && ["--", "-x", "-a", "-A"].contains(&attributes)
        {
            variables.insert(name.to_owned(), value);
        }
    }
    if reader.0.is_empty() { Ok(variables) } else { Err(Error::Environment) }
}

/// The values of a list by their numbers.
fn in_order(table: BTreeMap<String, String>) -> Vec<String> {
    let mut elements: Vec<(usize, String)> = table
        .into_iter()
        .filter_map(|(number, value)| Some((number.parse().ok()?, value)))
        .collect();
    elements.sort_unstable();
    elements.into_iter().map(|(_, value)| value).collect()
}

/// The text that is left.
struct Reader<'a>(&'a str);

impl Reader<'_> {
    fn skip(&mut self, text: &str) -> bool {
        let rest = self.0.strip_prefix(text);
        self.0 = rest.unwrap_or(self.0);
        rest.is_some()
    }

    fn next(&mut self) -> Result<char> {
        let mut characters = self.0.chars();
        let next = characters.next().ok_or(Error::Environment)?;
        self.0 = characters.as_str();
        Ok(next)
    }

    /// The elements `[<key>]=<value>` of a list or a table up to `)`.
    fn elements(&mut self) -> Result<Variable> {
        let mut table = BTreeMap::new();
        while !self.skip(")") {
            if self.skip(" ") {
                continue;
            }
            if !self.skip("[") {
                return Err(Error::Environment);
            }
            let key = self.word()?;
            if !self.skip("]=") {
                return Err(Error::Environment);
            }
            table.insert(key, self.word()?);
        }
        Ok(Variable::Table(table))
    }

    /// A word in the quotes that bash gives it: none, `"…"` or `$'…'`.
    fn word(&mut self) -> Result<String> {
        // An escape stands for a byte, and several of them for a character.
        let mut word = Vec::new();
        let push = |word: &mut Vec<u8>, next: char| {
            word.extend_from_slice(next.encode_utf8(&mut [0; 4]).as_bytes());
        };
        if self.skip("$'") {
            while !self.skip("'") {
                match self.next()? {
                    '\\' => {
                        let escaped = self.escape()?;
                        word.push(escaped);
                    }
                    next => push(&mut word, next),
                }
            }
        } else if self.skip("\"") {
            while !self.skip("\"") {
                let next = self.next()?;
                push(&mut word, if next == '\\' { self.next()? } else { next });
            }
        } else {
            let end = self.0.find([']', ' ', ')', '\n']).ok_or(Error::Environment)?;
            let (start, rest) = self.0.split_at(end);
            self.0 = rest;
            word.extend_from_slice(start.as_bytes());
        }
        Ok(String::from_utf8_lossy(&word).into_owned())
    }

    /// The byte for which an escape stands in `$'…'`, after the backslash.
    fn escape(&mut self) -> Result<u8> {
        Ok(match self.next()? {
            'a' => 0x07,
            'b' => 0x08,
            'e' | 'E' => 0x1b,
            'f' => 0x0c,
            'n' => b'\n',
            'r' => b'\r',
            't' => b'\t',
            'v' => 0x0b,
            digit @ '0'..='7' => {
                let mut code = digit.to_digit(8).unwrap_or_default();
                for _ in 0..2 {
                    if let Some(digit) = self.0.chars().next().and_then(|next| next.to_digit(8)) {
                        code = code * 8 + digit;
                        self.next()?;
                    }
                }
                u8::try_from(code).map_err(|_| Error::Environment)?
            }
            other => u8::try_from(other).map_err(|_| Error::Environment)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_have_the_quotes_of_bash() {
        let text = concat!(
            "declare -x a=\"b \\\"c\\\" \\$d\"\n",
            "declare -- lines=$'one\\ntwo\\'\\033'\n",
            "declare -a list=([0]=\"a\" [1]=$'b\\t' [10]=\"c d\")\n",
            "declare -A table=([key]=\"1\" [\"a b\"]=\"2\" )\n",
            "declare -a empty=()\n",
            // In the locale C, and in one with UTF-8.
            "declare -x bytes=$'caf\\303\\251 \\342\\202\\254\\n'\n",
            "declare -x characters=\"café €\"\n",
            "declare -x unset\n",
            "declare -a no_list\n",
            "declare -A no_table\n",
            "declare -ir number=\"3\"\n",
            "declare -- BASH_VERSION=\"5\"\n",
        );
        let variables = variables(text).unwrap();
        let text =
            |value: &str, is_exported| Variable::Text { value: value.to_owned(), is_exported };
        let list =
            |elements: &[&str]| Variable::List(elements.iter().map(ToString::to_string).collect());
        let table =
            [("key", "1"), ("a b", "2")].map(|(key, value)| (key.to_owned(), value.to_owned()));
        let expected = BTreeMap::from([
            ("a", text("b \"c\" $d", true)),
            ("lines", text("one\ntwo'\x1b", false)),
            ("list", list(&["a", "b\t", "c d"])),
            ("table", Variable::Table(table.into())),
            ("empty", list(&[])),
            ("no_list", list(&[])),
            ("no_table", Variable::Table(BTreeMap::new())),
            ("bytes", text("café €\n", true)),
            ("characters", text("café €", true)),
        ]);
        assert_eq!(
            variables,
            expected.into_iter().map(|(name, value)| (name.to_owned(), value)).collect()
        );
    }
}
