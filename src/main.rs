use std::{
    ffi::{OsStr, OsString},
    fs,
    path::PathBuf,
    str::FromStr,
};

#[derive(Debug, Clone)]
struct ExampleResult {
    name: String,
    success: bool,
    error_message: Option<String>,
}

use anyhow::{Context, anyhow};
use cargo_toml::Manifest;
use clap::Parser;
use tap::Tap;
use xshell::{Shell, cmd};

#[derive(Parser)] // requires `derive` feature
#[clap(name = "cargo", color = clap::ColorChoice::Always)]
#[clap(bin_name = "cargo")]
enum Cargo {
    Examples(Examples),
}

/// Cargo subcommand to run all examples for any locally cloned crate
#[derive(Parser)]
#[clap(version, about, long_about = None, args_conflicts_with_subcommands = true, color = clap::ColorChoice::Always)]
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

    /// Continue running remaining examples even if some fail
    #[clap(long)]
    continue_on_error: bool,

    /// Show summary of example execution results at the end
    #[clap(long)]
    summary: bool,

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

#[allow(clippy::too_many_lines)]
fn main() -> anyhow::Result<()> {
    let Cargo::Examples(cli) = Cargo::parse();
    let sh = Shell::new()?;
    let mut results = Vec::new();

    let manifest_path = cli
        .manifest_path
        .unwrap_or(PathBuf::from_str("Cargo.toml").unwrap());

    if !manifest_path.is_file() {
        return Err(anyhow!(
            "the manifest-path must be a path to a Cargo.toml file"
        ));
    }

    let root_dir = manifest_path
        .parent()
        .context("Cargo.toml does not have parent directory")?;

    let examples_dir = root_dir.to_path_buf().tap_mut(|p| p.push("examples"));

    // examples can be:
    // - <project>/examples/example_foo.rs
    //   - in this case the example can be called by `cargo run --example example_foo
    // - <project>/examples/example_bar/main.rs
    //   - in this case the example can be called by `cargo run --example example_bar
    // - <project>/examples/example_baz/Cargo.toml
    //   - this is not really an example but more of a project directory in
    //     examples directory cargo does not recognize this as an example, but a
    //     lot of projects use this for more involved examples
    //   - this can be ran as `cargo run --manifest-path examples/example_baz/Cargo.toml`

    let mut examples: Vec<Example> = fs::read_dir(examples_dir)?
        .filter_map(std::result::Result::ok) // ignore entries with errors
        .map(|entry| entry.path())
        .filter_map(|path| {
            if path.is_file() {
                // filter out files with .rs extension
                if path.extension().is_some_and(|ext| ext == "rs") {
                    // take the file name without extension
                    return Some(Example::File(path));
                }
            } else if path.is_dir() {
                // filter out directories without main.rs or Cargo.toml inside them

                let example_main_path = path.clone().tap_mut(|p| p.push("main.rs"));
                if example_main_path.is_file() {
                    // return the name of directory
                    return Some(Example::MultiFile(example_main_path));
                }

                let example_manifest_path = path.clone().tap_mut(|p| p.push("Cargo.toml"));
                if example_manifest_path.is_file() {
                    // return the path to manifest file
                    return Some(Example::SubProject(example_manifest_path));
                }
            }

            None
        })
        .filter(|example| example.name().is_some())
        .collect::<Vec<_>>()
        .tap_mut(|examples| examples.sort_by(|a, b| a.name().unwrap().cmp(b.name().unwrap()))); // sort the files, so output and execution is deterministic when using `from`

    // Examples can also exist in an arbitrary path defined in an [[example]] block in the project's manifest
    // Only add them if we haven't already discovered them from the filesystem

    let manifest = Manifest::from_path(manifest_path.clone())?;
    for name in manifest
        .example
        .iter()
        .filter_map(|product| product.name.clone())
    {
        let example_name = OsString::from(name);
        // Only add if we don't already have an example with this name
        if !examples.iter().any(|ex| ex.name() == Some(example_name.as_os_str())) {
            examples.push(Example::Named(example_name));
        }
    }

    if cli.list {
        // print all examples, unfiltered
        for example in &examples {
            println!("{}", example.name().unwrap().to_string_lossy());
        }
        return Ok(());
    }

    // if `from` is not specified run all examples
    let mut run_examples = cli.from.is_none();

    // if 'features' is specified pass them allong to cargo
    let features = if cli.features.is_empty() {
        String::new()
    } else {
        let mut f = "--features=".to_owned();
        f.push_str(cli.features.join(",").as_str());
        f
    };

    for example in &examples {
        if let Some(ref from) = cli.from {
            // execute only example starting with `from`, if `from` is specified
            if from == example.name().unwrap() {
                run_examples = true;
            }
        }

        // skip any examples specified in the `skip` arg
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
            Example::SubProject(manifest_path) => {
                cmd!(sh, "cargo run --manifest-path {manifest_path} {features}")
            }
        };

        let example_name = example.name().unwrap().to_string_lossy().to_string();
        
        let result = if let Some(ref args) = cli.cargo_args {
            command.arg(args).run()
        } else {
            command.run()
        };

        let example_result = match result {
            Ok(_) => {
                ExampleResult {
                    name: example_name.clone(),
                    success: true,
                    error_message: None,
                }
            }
            Err(e) => {
                let error_msg = format!("{}", e);
                if cli.continue_on_error {
                    eprintln!("❌ Example '{}' failed: {}", example_name, error_msg);
                    ExampleResult {
                        name: example_name.clone(),
                        success: false,
                        error_message: Some(error_msg),
                    }
                } else {
                    return Err(e.into());
                }
            }
        };

        if cli.summary || cli.continue_on_error {
            results.push(example_result);
        }
    }

    // Print summary if requested
    if cli.summary && !results.is_empty() {
        println!();
        println!("📊 Example Execution Summary:");
        println!("{}", "═".repeat(40));
        
        let mut success_count = 0;
        let mut failure_count = 0;
        
        for result in &results {
            if result.success {
                println!("🟢 {}", result.name);
                success_count += 1;
            } else {
                println!("🔴 {} - {}", result.name, result.error_message.as_deref().unwrap_or("Unknown error"));
                failure_count += 1;
            }
        }
        
        println!("{}", "═".repeat(40));
        println!("🎯 Total: {} | 🟢 Passed: {} | 🔴 Failed: {}", 
                 success_count + failure_count, success_count, failure_count);
        
        if failure_count > 0 {
            println!("⚠️  Some examples failed. Consider fixing them.");
        } else {
            println!("🎉 All examples executed successfully!");
        }
    }

    // Exit with error code if any examples failed and we're using continue_on_error
    if cli.continue_on_error && results.iter().any(|r| !r.success) {
        std::process::exit(1);
    }

    Ok(())
}
