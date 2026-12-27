pub async fn run() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            std::env::var("RUST_LOG")
                .unwrap_or_else(|_| {
                    "error,eli=warn,eli_cli=warn".to_string()
                }),
        )
        .with_writer(std::io::stderr)
        .init();

    // A double-click on Market Search.app runs this binary with no arguments
    // (older macOS adds a -psn_* serial number clap would reject). That's a
    // person, not a terminal: run setup through dialogs.
    if setup_launched_as_app() {
        return cmd_setup_gui(SetupArgs::default()).await;
    }

    // Let clap handle --help/--version/parse errors itself: help exits 0
    // (agents script `cmd --help && next`), parse errors exit 2 with clap's
    // formatting. Routing these through anyhow printed help behind an
    // "Error:" prefix and exited 1 on every --help.
    let cli = match Cli::try_parse_from(name_bare_argument(std::env::args_os().collect())) {
        Ok(cli) => cli,
        Err(e) => {
            // Real arg errors (not --help/--version) get an audit-trail line
            // before clap prints and exits.
            if !matches!(
                e.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) {
                audit_log_arg_error(&e.to_string());
            }
            e.exit()
        }
    };

    match cli.cmd {
        None => {
            // Default: show help. (Previously launched the chat agent; that's gone.)
            use clap::CommandFactory as _;
            Cli::command().print_help()?;
            println!();
            println!("New here? Run: market-search setup  (connects Claude, Cursor, VS Code and more)");
            Ok(())
        }
        Some(Command::Setup(args)) => cmd_setup(args).await,
        Some(Command::AgentSetup) => cmd_agent_setup().await,
        Some(Command::Init) => cmd_init().await,
        Some(Command::Config { set, value }) => cmd_config(set, value).await,
        Some(Command::ToolInfo { path }) => cmd_tool_info(path),
        Some(Command::Finance { cmd }) => run_finance_with_audit(cmd).await,
        Some(Command::Web { cmd }) => cmd_web(cmd).await,
        Some(Command::Mcp(args)) => {
            if let Some(McpSubcommand::Share(share_args)) = args.cmd {
                cmd_mcp_share(share_args).await
            } else if let Some(McpSubcommand::Service(service_args)) = args.cmd {
                cmd_mcp_service(service_args).await
            } else if args.check {
                println!("market-search {} mcp --check", env!("CARGO_PKG_VERSION"));
                for line in mcp_capability_report() {
                    println!("  {line}");
                }
                Ok(())
            } else if args.http {
                cmd_mcp_http(&args.host, args.port).await
            } else {
                cmd_mcp().await
            }
        }
        Some(Command::Picks { cmd }) => cmd_picks(cmd).await,
        Some(Command::Feedback(args)) => cmd_feedback(args).await,
    }
}

async fn cmd_finance(cmd: FinanceCommand) -> Result<()> {
    match cmd {
        FinanceCommand::Timeseries(args) => cmd_finance_timeseries(args).await,
        FinanceCommand::Movers(args) => cmd_finance_movers(args).await,
        FinanceCommand::Fundamentals(args) => cmd_finance_fundamentals(args).await,
        FinanceCommand::Search(args) => cmd_finance_search(args).await,
        FinanceCommand::Filings(args) | FinanceCommand::Sec(args) => {
            cmd_finance_filings(args).await
        }
        FinanceCommand::Schedule(args) => cmd_finance_schedule(args).await,
        FinanceCommand::RatePath(args) => cmd_finance_rate_path(args).await,
        FinanceCommand::Odds(args) => cmd_finance_odds(args).await,
        FinanceCommand::Options(args) => cmd_finance_options(args).await,
        FinanceCommand::Sync(args) => cmd_finance_sync(args).await,
        FinanceCommand::Paper(args) => cmd_finance_paper(args).await,
        FinanceCommand::Log(args) => cmd_finance_log(args),
        FinanceCommand::Insider(args) => cmd_finance_insider(args).await,
        FinanceCommand::Short(args) => cmd_finance_short(args).await,
        FinanceCommand::Ibkr(args) => cmd_finance_ibkr(args).await,
        FinanceCommand::Auctions(args) => cmd_finance_auctions(args).await,
        FinanceCommand::Cot(args) => cmd_finance_cot(args).await,
        FinanceCommand::Curve(args) => cmd_finance_curve(args).await,
        FinanceCommand::Nyfed(args) => cmd_finance_nyfed(args).await,
        FinanceCommand::Volsurface(args) => cmd_finance_volsurface(args).await,
        FinanceCommand::Stress(args) => cmd_finance_stress(args).await,
        FinanceCommand::Fiscal(args) => cmd_finance_fiscal(args).await,
        FinanceCommand::Ecb(args) => cmd_finance_ecb(args).await,
        FinanceCommand::Eia(args) => cmd_finance_eia(args).await,
        FinanceCommand::Bis(args) => cmd_finance_bis(args).await,
        FinanceCommand::Boj(args) => cmd_finance_boj(args).await,
        FinanceCommand::Boe(args) => cmd_finance_boe(args).await,
        FinanceCommand::Bonds(args) => cmd_finance_bonds(args).await,
    }
}

/// `finance options NVDA` reads as `finance options --ticker NVDA`: when a finance command that
/// takes one obvious subject is followed by a bare word, put that subject's flag in front of it.
fn name_bare_argument(mut args: Vec<std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    let Some(at) = args.iter().skip(1).position(|a| a == "finance").map(|i| i + 1) else {
        return args;
    };
    let flag = match args.get(at + 1).and_then(|a| a.to_str()) {
        Some("options" | "insider" | "short" | "filings" | "sec") => "--ticker",
        Some("timeseries" | "fundamentals") => "--tickers",
        Some("curve") => "--commodity",
        Some("cot") => "--query",
        Some("bonds") => "--issuer",
        _ => return args,
    };
    let bare = args
        .get(at + 2)
        .and_then(|a| a.to_str())
        .is_some_and(|a| !a.is_empty() && !a.starts_with('-') && a != "help");
    if bare {
        args.insert(at + 2, flag.into());
    }
    args
}

#[cfg(test)]
mod bare_argument_tests {
    use super::name_bare_argument;

    fn run(line: &str) -> String {
        let args = line.split(' ').map(Into::into).collect();
        let out: Vec<_> = name_bare_argument(args).into_iter().map(|a| a.into_string().unwrap()).collect();
        out.join(" ")
    }

    #[test]
    fn a_bare_subject_gets_its_flag_and_everything_else_is_left_alone() {
        assert_eq!(run("m finance options NVDA --all"), "m finance options --ticker NVDA --all");
        assert_eq!(run("m finance cot crude"), "m finance cot --query crude");
        for same in ["m finance options --ticker NVDA", "m finance odds sync", "m finance curve --list", "m setup --list", "m finance"] {
            assert_eq!(run(same), same);
        }
    }
}
