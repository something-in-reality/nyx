//! The text of the expressions of an evaluation, and positions in it.

use std::{cell::OnceCell, fmt, path::Path, rc::Rc};

/// A position in the text of an expression: an offset into the concatenation of all sources, or none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Pos(u32);

impl Pos {
    pub(crate) const NONE: Self = Self(0);
}

/// All sources of an evaluation, in the order in which they were read.
#[derive(Debug, Default)]
pub(crate) struct Sources {
    sources: Vec<Rc<Source>>,
}

/// One source.
#[derive(Debug)]
pub(crate) struct Source {
    /// The position of the first byte.
    start: u32,
    /// The path of a file, or none for an expression given as a string.
    pub(crate) path: Option<Box<Path>>,
    pub(crate) text: Box<[u8]>,
    /// The offsets of the lines.
    lines: OnceCell<Vec<u32>>,
}

/// A source, a line and a column, of which the first is 1.
#[derive(Debug)]
pub(crate) struct Location {
    pub(crate) source: Rc<Source>,
    pub(crate) line: usize,
    pub(crate) column: usize,
}

impl Sources {
    /// Adds a source. Returns none when the sources exceed 4 GB.
    pub(crate) fn add(&mut self, path: Option<&Path>, text: Vec<u8>) -> Option<Rc<Source>> {
        let start = self
            .sources
            .last()
            .map_or(Some(1), |last| last.at(last.text.len()).0.checked_add(1))?;
        u32::try_from(text.len()).ok()?.checked_add(start)?;
        let source = Rc::new(Source {
            start,
            path: path.map(Into::into),
            text: text.into(),
            lines: OnceCell::new(),
        });
        self.sources.push(Rc::clone(&source));
        Some(source)
    }

    pub(crate) fn locate(&self, pos: Pos) -> Option<Location> {
        let index = self.sources.partition_point(|source| source.start <= pos.0).checked_sub(1)?;
        let source = Rc::clone(&self.sources[index]);
        let offset = pos.0 - source.start;
        let lines = source.lines();
        let line = lines.partition_point(|&start| start <= offset);
        let column = (offset - lines[line - 1]) as usize + 1;
        Some(Location { source, line, column })
    }
}

impl Source {
    /// The position of a byte of this source.
    #[expect(clippy::cast_possible_truncation, reason = "`Sources::add` limits the length")]
    pub(crate) fn at(&self, offset: usize) -> Pos {
        Pos(self.start + offset as u32)
    }

    #[expect(clippy::cast_possible_truncation, reason = "`Sources::add` limits the length")]
    fn lines(&self) -> &[u32] {
        self.lines.get_or_init(|| {
            let ends = memchr::memchr_iter(b'\n', &self.text).map(|end| end as u32 + 1);
            std::iter::once(0).chain(ends).collect()
        })
    }
}

impl fmt::Display for Location {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.source.path {
            Some(path) => write!(f, "{}:{}:{}", path.display(), self.line, self.column),
            None => write!(f, "«string»:{}:{}", self.line, self.column),
        }
    }
}
