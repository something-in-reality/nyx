//! Evaluating.

use std::io::{self, Write as _};

use anyhow::Result;
use clap::Args;

use super::{OneInstallable, or_default, print};
use crate::evaluation::{Format, evaluate};
use crate::installable::Installable;
use crate::options::Options;

#[derive(Debug, Args)]
pub(super) struct Eval {
    #[command(flatten)]
    installable: OneInstallable,
    /// Print the result of this function for the value
    #[arg(long, value_name = "FUNCTION")]
    apply: Option<String>,
    /// Print the value as JSON
    #[arg(long, conflicts_with = "raw")]
    json: bool,
    /// Print a string as it is
    #[arg(long)]
    raw: bool,
}

impl Eval {
    pub(super) fn run(&self, options: &Options) -> Result<()> {
        let OneInstallable { installable, evaluation } = &self.installable;
        let configuration = options.configuration()?;
        let (_, opened) = options.open_both()?;
        let text = or_default(installable.as_slice(), evaluation)[0];
        let attribute = Installable::attribute(text, evaluation.has_expression())?;
        let format = match (self.json, self.raw) {
            (true, _) => Format::Json,
            (_, true) => Format::Raw,
            _ => Format::Nix,
        };
        let text = evaluate(&opened, &configuration, evaluation, |evaluation| {
            evaluation.print(&attribute, self.apply.as_deref(), format)
        })?;
        if self.raw {
            return Ok(io::stdout().write_all(text.as_bytes())?);
        }
        print(&text)
    }
}
