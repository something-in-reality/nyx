//! Building.

use std::path::{self, Path, PathBuf};

use ::store::Missing;
use anstream::eprintln;
use anyhow::{Result, bail};
use clap::Args;
use serde_json::Value as Json;

use super::{Installables, Target, build, prepare, print, store::with_unit};
use crate::options::Options;
use crate::stores::Opened;

#[derive(Debug, Args)]
#[expect(clippy::struct_excessive_bools, reason = "each one is an option")]
pub(super) struct Build {
    #[command(flatten)]
    installables: Installables,
    /// Do not create links to the outputs
    #[arg(long)]
    no_link: bool,
    /// The path of the link to the first output
    #[arg(long, short, default_value = "result", value_name = "PATH")]
    out_link: PathBuf,
    /// Print the paths of the outputs
    #[arg(long)]
    print_out_paths: bool,
    /// Print the derivations and their outputs as JSON
    #[arg(long)]
    json: bool,
    /// Print what would be built and copied
    #[arg(long)]
    dry_run: bool,
    /// Make the output the next generation of this profile
    #[arg(long, value_name = "PATH")]
    profile: Option<PathBuf>,
}

impl Build {
    pub(super) fn run(&self, options: &Options) -> Result<()> {
        let (settings, _) = options.settings()?;
        let (opened, evaluation) = options.open_both()?;
        let targets = self.installables.resolve(&settings, &evaluation, &*opened.store)?;
        if self.dry_run {
            let missing = prepare(&targets, &evaluation, &opened)?;
            print_missing(&opened.builder.missing(&missing)?);
        } else {
            build(&targets, &evaluation, &opened)?;
        }
        if !self.no_link && !self.dry_run && opened.store.directory().is_some() {
            for (index, target) in targets.iter().enumerate() {
                for (name, path) in target.paths() {
                    let mut link = self.out_link.clone().into_os_string();
                    if index > 0 {
                        link.push(format!("-{index}"));
                    }
                    if name != "out" {
                        link.push(format!("-{name}"));
                    }
                    opened.store.add_root(link.as_ref(), path)?;
                }
            }
        }
        if let Some(profile) = &self.profile {
            set_profile(&opened, profile, &targets)?;
        }
        if self.json {
            print(&Json::from_iter(targets.iter().map(Target::json)).to_string())?;
        }
        if self.print_out_paths {
            for (_, path) in targets.iter().flat_map(Target::paths) {
                print(&path.to_string())?;
            }
        }
        Ok(())
    }
}

/// Lets a profile lead to the one path of `targets`.
pub(super) fn set_profile(opened: &Opened, profile: &Path, targets: &[Target]) -> Result<()> {
    let paths: Vec<_> = targets.iter().flat_map(Target::paths).collect();
    let [(_, path)] = &*paths else {
        bail!("'--profile' needs one path, and there are {}", paths.len());
    };
    Ok(::store::set_profile(&*opened.store, &path::absolute(profile)?, path)?)
}

fn print_missing(missing: &Missing) {
    match missing.builds.len() {
        0 => {}
        1 => eprintln!("this derivation will be built:"),
        count => eprintln!("these {count} derivations will be built:"),
    }
    missing.builds.iter().for_each(|path| eprintln!("  {path}"));
    let sizes = format!(
        "({} download, {} unpacked)",
        with_unit(missing.download_size).trim(),
        with_unit(missing.nar_size).trim()
    );
    match missing.copies.len() {
        0 => {}
        1 => eprintln!("this path will be fetched {sizes}:"),
        count => eprintln!("these {count} paths will be fetched {sizes}:"),
    }
    let mut copies: Vec<_> = missing.copies.iter().collect();
    copies.sort_unstable_by_key(|path| path.name());
    for path in copies {
        eprintln!("  {path}");
    }
    if !missing.unknown.is_empty() {
        eprintln!("don't know how to build these paths:");
        missing.unknown.iter().for_each(|path| eprintln!("  {path}"));
    }
}
