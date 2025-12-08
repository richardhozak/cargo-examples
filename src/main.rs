use std::{
    ffi::{OsStr, OsString},
    fs,
    path::PathBuf,
};

use anyhow::{Context, anyhow};
use cargo_toml::Manifest;
use clap::Parser;
use tap::Tap;
use xshell::{Shell, cmd};

#[derive(Parser)] // requires `derive` feature
#[clap(name = "cargo")]
#[clap(bin_name = "cargo")]
enum Cargo {
    Examples(Examples),
}

/// Cargo subcommand to run all examples for any locally cloned crate
#[derive(Parser)]
#[clap(version, about, long_about = None, args_conflicts_with_subcommands = true)]
struct Examples {
    /// Path to Cargo.toml
    #[clap(long, value_parser, value_name = "FILE")]
    manifest_path: Option<PathBuf>,

    /// List *all* examples and print them out before running any
    #[clap(short, long)]
    list: bool,

    /// Print example name before running
    #[clap(short, long)]
    print: bool,

    /// Run example starting with <EXAMPLE>
    #[clap(short, long, value_name = "EXAMPLE")]
    from: Option<OsString>,

    /// Do not run any examples, useful when combined with `--list`, or `--from` + `--print`
    #[clap(short, long)]
    no_run: bool,

    /// Skip <EXAMPLE> when running. (--skip=example1,example2)
    #[clap(
        short,
        long,
        value_parser,
        use_value_delimiter = true,
        value_name = "EXAMPLE"
    )]
    skip: Vec<OsString>,

    /// Run examples with <FEATURES> enabled. (--features=feature1,feature2)
    #[clap(
        short = 'F',
        long,
        value_parser,
        use_value_delimiter = true,
        value_name = "FEATURES"
    )]
    features: Vec<String>,

    /// Pass these arguments along to cargo when running
    #[clap(raw = true)]
    cargo_args: Option<String>,
}

enum Example {
    File(PathBuf),
    MultiFile(PathBuf),
    SubProject(PathBuf),
    Named(OsString),
}

impl Example {
    fn name(&self) -> Option<&OsStr> {
        match self {
            Example::File(path) => Some(path.file_stem()?),
            Example::SubProject(path) | Example::MultiFile(path) => {
                Some(path.parent()?.file_name()?)
            }
            Example::Named(name) => Some(name.as_os_str()),
        }
    }
}

/// Recursively search for Cargo.toml starting from current directory and walking up
fn find_manifest() -> Option<PathBuf> {
    let mut path = std::env::current_dir().ok()?;
    loop {
        let manifest = path.join("Cargo.toml");
        if manifest.exists() {
            return Some(manifest);
        }
        if !path.pop() {
            return None;
        }
    }
}

#[allow(clippy::too_many_lines)]
fn main() -> anyhow::Result<()> {
    let Cargo::Examples(cli) = Cargo::parse();
    let sh = Shell::new()?;

    // 1. Find manifest recursively if not provided
    let manifest_path = match cli.manifest_path {
        Some(path) => path,
        None => find_manifest().ok_or_else(|| {
            anyhow!("Could not find Cargo.toml in this directory or any parent directory")
        })?,
    };

    if !manifest_path.exists() {
        return Err(anyhow!(
            "the manifest-path must be a path to a Cargo.toml file"
        ));
    }

    // 2. Canonicalize path to absolute path.
    // This fixes the bug where parent of "Cargo.toml" is "" (empty string), which causes
    // "os error 3" on Windows when trying to change directory to it.
    let manifest_path = fs::canonicalize(&manifest_path)
        .context("Failed to resolve absolute path for Cargo.toml")?;

    let root_dir = manifest_path
        .parent()
        .context("Cargo.toml does not have parent directory")?;

    let examples_dir = root_dir.to_path_buf().tap_mut(|p| p.push("examples"));

    // 3. Check if examples dir exists before trying to read it
    let mut examples: Vec<Example> = if examples_dir.exists() && examples_dir.is_dir() {
        fs::read_dir(examples_dir)?
            .filter_map(std::result::Result::ok)
            .map(|entry| entry.path())
            .filter_map(|path| {
                if path.is_file() {
                    // filter out files with .rs extension
                    if path.extension().is_some_and(|ext| ext == "rs") {
                        return Some(Example::File(path));
                    }
                } else if path.is_dir() {
                    let example_main_path = path.clone().tap_mut(|p| p.push("main.rs"));
                    if example_main_path.is_file() {
                        return Some(Example::MultiFile(example_main_path));
                    }

                    let example_manifest_path = path.clone().tap_mut(|p| p.push("Cargo.toml"));
                    if example_manifest_path.is_file() {
                        return Some(Example::SubProject(example_manifest_path));
                    }
                }
                None
            })
            .filter(|example| example.name().is_some())
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };

    // Load named examples from Cargo.toml [[example]] entries
    let manifest = Manifest::from_path(manifest_path.clone())?;
    for name in manifest
        .example
        .iter()
        .filter_map(|product| product.name.clone())
    {
        if !examples.iter().any(|e| e.name() == Some(OsStr::new(&name))) {
            examples.push(Example::Named(name.into()));
        }
    }

    // Sort to ensure deterministic output
    examples.sort_by(|a, b| a.name().unwrap().cmp(b.name().unwrap()));

    if cli.list {
        for example in &examples {
            println!("{}", example.name().unwrap().to_string_lossy());
        }
    }

    let mut run_examples = cli.from.is_none();

    let features = if cli.features.is_empty() {
        String::new()
    } else {
        let mut f = "--features=".to_owned();
        f.push_str(cli.features.join(",").as_str());
        f
    };

    for example in &examples {
        if let Some(ref from) = cli.from
            && from == example.name().unwrap()
        {
            run_examples = true;
        }

        if cli.skip.iter().any(|s| *s == example.name().unwrap()) {
            continue;
        }

        if !run_examples {
            continue;
        }

        if cli.print {
            println!("{}", example.name().unwrap().to_string_lossy());
        }

        if cli.no_run {
            continue;
        }

        // Change to project root so cargo commands run correctly
        sh.change_dir(root_dir);

        let command = match example {
            Example::File(_) | Example::Named(_) => {
                let name = example.name().unwrap();
                cmd!(
                    sh,
                    "cargo run --manifest-path {manifest_path} --example {name} {features}"
                )
            }
            Example::MultiFile(_) => {
                let name = example.name().unwrap();
                cmd!(
                    sh,
                    "cargo run --manifest-path {manifest_path} --example {name} {features}"
                )
            }
            Example::SubProject(sub_manifest) => {
                cmd!(sh, "cargo run --manifest-path {sub_manifest} {features}")
            }
        };

        if let Some(ref args) = cli.cargo_args {
            command.arg(args).run()?;
        } else {
            command.run()?;
        }
    }

    Ok(())
}
