//! Command line surface.

mod actions;
mod cache_paths;
mod init;
mod list;
mod migrate;
mod plugins;
mod show_env;

use crate::config::loader::{self, Discovered};
use crate::config::validate;
use crate::error::{Result, ShlaneError};
use crate::runtime;
use clap::{CommandFactory, Parser, Subcommand};
use clap_complete::Shell;
use std::env;
use std::io;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "shlane")]
#[command(version)]
#[command(about = "A fastlane-like tool written in Rust", long_about = None)]
pub struct Cli {
    /// Use this config file instead of searching for one
    #[arg(short = 'f', long, global = true, value_name = "PATH")]
    file: Option<PathBuf>,

    /// Work from this directory
    #[arg(short = 'C', long, global = true, value_name = "DIR")]
    cwd: Option<PathBuf>,

    /// Show more detail
    #[arg(short = 'v', long, global = true, conflicts_with = "quiet")]
    verbose: bool,

    /// Only report errors
    #[arg(short = 'q', long, global = true)]
    quiet: bool,

    /// Emit one JSON event per line instead of human-readable output
    #[arg(long, global = true)]
    json: bool,

    /// Select `.env.<profile>`
    #[arg(long, global = true, value_name = "PROFILE")]
    env: Option<String>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum ActionCommands {
    /// List every action
    List,
    /// Show one action's arguments
    Show {
        #[arg(help = "Action name")]
        name: String,
    },
    /// Run one action without a config file and print its outputs
    ///
    /// A single output prints as its bare value, so it can be captured:
    /// `API_KEY=$(shlane action run asc_api_key key_id=... issuer_id=... key=...)`
    Run {
        #[arg(help = "Action name")]
        name: String,

        /// The action's arguments, e.g. key_id=ABC123
        #[arg(value_name = "KEY=VALUE")]
        params: Vec<String>,

        /// Print what would run without running it
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
enum PluginCommands {
    /// Fetch a plugin, declare it in the config, and lock its checksum
    Add {
        #[arg(value_name = "SOURCE", help = "github:owner/repo@tag, or a git URL")]
        source: String,
    },
    /// Undeclare a plugin and delete what was fetched for it
    Remove {
        #[arg(value_name = "NAME")]
        name: String,

        /// Remove it even though lanes still call its actions
        #[arg(long)]
        force: bool,
    },
    /// Fetch the plugins the config declares with a source
    Install {
        /// Fetch again even when the plugin is already installed
        #[arg(long)]
        force: bool,
    },
    /// Show every plugin, its actions and its checksum
    List,
    /// Record each plugin's checksum in shlane-plugins.lock
    Lock,
    /// Ask each plugin to describe itself and compare with its manifest
    Verify,
}

#[derive(Subcommand)]
enum Commands {
    /// Run a lane defined in the config file
    Run {
        #[arg(help = "Name of the lane to execute")]
        name: String,

        /// Key-value parameters, e.g. target=production
        ///
        /// Not a trailing_var_arg: that swallowed flags written after the lane
        /// name, so `shlane run beta target=x --dry-run` silently ignored the
        /// flag. Parameters are always `key=value`, so they never look like one.
        #[arg(value_name = "KEY=VALUE")]
        params: Vec<String>,

        /// Print what would run without running it
        #[arg(long)]
        dry_run: bool,

        /// Write results to a file, e.g. junit:reports/shlane.xml (repeatable)
        #[arg(long, value_name = "FORMAT:PATH")]
        report: Vec<String>,
    },

    /// List the lanes in the config file
    #[command(alias = "lanes")]
    List,

    /// Check the config file without running anything
    Validate,

    /// Write a starter config file for this project
    Init {
        /// Overwrite an existing config file
        #[arg(long)]
        force: bool,
    },

    /// Show the built-in actions
    Action {
        #[command(subcommand)]
        command: ActionCommands,
    },

    /// Show the environment a lane would run with
    Env {
        /// Include everything inherited from the process, not just this config
        #[arg(long)]
        all: bool,
    },

    /// Convert a Fastfile into a shlane.yaml
    Migrate {
        /// The Fastfile to read; found automatically by default
        #[arg(long, value_name = "PATH")]
        fastfile: Option<PathBuf>,

        /// Where to write the result
        #[arg(long, value_name = "PATH")]
        out: Option<PathBuf>,

        /// Overwrite an existing file
        #[arg(long)]
        force: bool,
    },

    /// Inspect the plugins this config loads
    Plugin {
        #[command(subcommand)]
        command: PluginCommands,
    },

    /// Report the paths a CI should cache for this config
    #[command(name = "cache-paths")]
    CachePaths,

    /// Print a shell completion script
    Completions {
        #[arg(value_enum)]
        shell: Shell,
    },

    /// Start an HTTP CI/CD trigger server
    Serve {
        /// Address to bind to
        #[arg(long, default_value = "127.0.0.1")]
        host: String,

        /// Port to listen on
        #[arg(long, default_value_t = 8080)]
        port: u16,

        /// Maximum number of queued runs before returning 429
        #[arg(long, default_value_t = 32)]
        max_queue: usize,

        /// Maximum number of runs to retain in history
        #[arg(long, default_value_t = 100)]
        max_history: usize,
    },
}

pub fn dispatch(cli: Cli) -> Result<()> {
    let base = match &cli.cwd {
        Some(dir) => dir.clone(),
        None => env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    };
    let file = cli.file.clone();
    let verbosity = if cli.quiet {
        runtime::Verbosity::Quiet
    } else if cli.verbose {
        runtime::Verbosity::Verbose
    } else {
        runtime::Verbosity::Normal
    };
    let profile = cli.env.clone();
    let json = cli.json;

    match cli.command {
        Commands::Run {
            name,
            params,
            dry_run,
            report,
        } => {
            let reports = report
                .iter()
                .map(|spec| crate::report::parse(spec))
                .collect::<std::result::Result<Vec<_>, String>>()
                .map_err(|message| ShlaneError::ConfigProblems {
                    path: PathBuf::from("--report"),
                    problems: vec![message],
                })?;

            let found = load(file.as_deref(), &base)?;
            let params = runtime::parse_params(params);
            runtime::run_lane(
                std::rc::Rc::new(found.config),
                &found.root,
                &name,
                params,
                runtime::Options {
                    dry_run,
                    reports,
                    verbosity,
                    json,
                    profile,
                },
            )
        }
        Commands::List => {
            let found = load(file.as_deref(), &base)?;
            list::print(&found.config, &found.path);
            Ok(())
        }
        Commands::Validate => {
            let found = load(file.as_deref(), &base)?;
            let registry = registry_for(&found)?;
            let problems = validate::check(&found.config, &registry);
            if problems.is_empty() {
                let lanes = found.config.lanes.len();
                println!("{} is valid ({lanes} lane(s))", found.path.display());
                return Ok(());
            }
            Err(ShlaneError::ConfigProblems {
                path: found.path,
                problems,
            })
        }
        Commands::Action { command } => {
            // Plugins only load when there is a config; `shlane action list`
            // still has to work outside a project.
            let registry = match load(file.as_deref(), &base) {
                Ok(found) => registry_for(&found)?,
                Err(_) => crate::actions::Registry::builtins(),
            };
            let registry = std::rc::Rc::new(registry);
            match command {
                ActionCommands::List => {
                    actions::list(&registry);
                    Ok(())
                }
                ActionCommands::Show { name } => actions::show(&registry, &name),
                ActionCommands::Run {
                    name,
                    params,
                    dry_run,
                } => actions::run(registry, &name, &params, &base, dry_run, verbosity, json),
            }
        }
        Commands::Plugin { command } => {
            let found = load(file.as_deref(), &base)?;
            match command {
                PluginCommands::Add { source } => plugins::add(&found, &source),
                PluginCommands::Remove { name, force } => plugins::remove(&found, &name, force),
                PluginCommands::Install { force } => plugins::install(&found, force),
                PluginCommands::List => plugins::list(&found),
                PluginCommands::Lock => plugins::lock(&found),
                PluginCommands::Verify => plugins::verify(&found),
            }
        }
        Commands::Env { all } => {
            let found = load(file.as_deref(), &base)?;
            show_env::show(&found, profile.as_deref(), all)
        }
        Commands::Migrate {
            fastfile,
            out,
            force,
        } => migrate::run(&base, fastfile.as_deref(), out.as_deref(), force),
        Commands::CachePaths => {
            let found = load(file.as_deref(), &base)?;
            cache_paths::print(&found.config, json);
            Ok(())
        }
        Commands::Init { force } => init::write(&base, force),
        Commands::Completions { shell } => {
            clap_complete::generate(
                shell,
                &mut Cli::command(),
                "shlane",
                &mut io::stdout().lock(),
            );
            Ok(())
        }
        Commands::Serve {
            host,
            port,
            max_queue,
            max_history,
        } => crate::serve::run(crate::serve::ServeOptions {
            host,
            port,
            max_queue,
            max_history,
            file,
            cwd: base,
            profile,
        }),
    }
}

/// Built-in actions plus whatever the config's `plugins:` bring in.
fn registry_for(found: &Discovered) -> Result<crate::actions::Registry> {
    let loaded = crate::plugin::load_all(&found.config, &found.root)?;
    Ok(crate::actions::Registry::builtins().with_plugins(crate::plugin::actions(loaded)))
}

fn load(file: Option<&std::path::Path>, base: &std::path::Path) -> Result<Discovered> {
    match file {
        Some(path) => loader::open(path),
        None => loader::discover(base),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serve_command_uses_expected_defaults() {
        let cli = Cli::try_parse_from(["shlane", "serve"]).expect("parse serve defaults");
        match cli.command {
            Commands::Serve {
                host,
                port,
                max_queue,
                max_history,
            } => {
                assert_eq!(host, "127.0.0.1");
                assert_eq!(port, 8080);
                assert_eq!(max_queue, 32);
                assert_eq!(max_history, 100);
            }
            _ => panic!("expected Commands::Serve"),
        }
    }

    #[test]
    fn serve_command_parses_custom_flags_and_global_options() {
        let cli = Cli::try_parse_from([
            "shlane",
            "-f",
            "custom.yaml",
            "-C",
            "/tmp/work",
            "--env",
            "prod",
            "serve",
            "--host",
            "0.0.0.0",
            "--port",
            "9090",
            "--max-queue",
            "16",
            "--max-history",
            "50",
        ])
        .expect("parse custom serve flags");

        assert_eq!(cli.file, Some(PathBuf::from("custom.yaml")));
        assert_eq!(cli.cwd, Some(PathBuf::from("/tmp/work")));
        assert_eq!(cli.env.as_deref(), Some("prod"));

        match cli.command {
            Commands::Serve {
                host,
                port,
                max_queue,
                max_history,
            } => {
                assert_eq!(host, "0.0.0.0");
                assert_eq!(port, 9090);
                assert_eq!(max_queue, 16);
                assert_eq!(max_history, 50);
            }
            _ => panic!("expected Commands::Serve"),
        }
    }
}
