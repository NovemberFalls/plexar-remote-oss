//! Command line: `support` and `agent` run on the machine being helped,
//! `call` and `devices` run on the helper's machine and are what the MCP server uses.
use plexar_remote::{Res, agent, exec, fleet, home, invite, operator, service};
use serde_json::{Value, json};

const USAGE: &str = "usage: plexar-remote <command>
  support <hub>                   get help: show a one-time code and ask before connecting
  join <link>                     use an invitation from your server
  enable-admin                    let the helpers of this managed computer use administrator rights and the lock screen
  uninstall                       stop being managed
  server-init <hub>               make this computer the server (needs PLEXAR_HUB_TOKEN)
  invite <name> [always]          add a computer to your server's list and print its join link; with `always`, helpers
                                  get in without asking the person at that computer
  devices                         list managed computers and whether they are online
  diag <check>                    run one read-only check on this computer";

#[derive(serde::Deserialize)]
struct Call {
    target: String,
    request: exec::Request,
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    if let Err(e) = run(&args).await {
        println!("{}", json!({ "error": e.to_string() }));
        std::process::exit(1);
    }
}

async fn run(args: &[&str]) -> Res<()> {
    match args {
        ["support", hub] => agent::support(hub).await,
        ["join", link] => {
            println!("{}", invite::join(link, &std::env::current_exe()?).await?);
            Ok(())
        }
        ["uninstall"] => {
            agent::unmanage(&std::env::current_exe()?)?;
            println!("Removed. No operator can connect any more. The audit log stays in {}", home()?.display());
            Ok(())
        }
        ["enable-admin"] => {
            agent::enable_admin(&std::env::current_exe()?)?;
            println!("Administrator access is on.");
            Ok(())
        }
        ["start"] => agent::start(&std::env::current_exe()?),
        ["agent" | "service-agent"] => agent::managed().await,
        ["service"] => service::run(),
        ["exec"] => service::exec_child(),
        ["service-install" | "service-remove", ..] => service::elevated(args),
        ["version"] => {
            println!("{}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        ["server-init", hub] => {
            let token = std::env::var("PLEXAR_HUB_TOKEN").map_err(|_| "set PLEXAR_HUB_TOKEN first")?;
            operator::init(hub, &token).map(drop)
        }
        ["invite", name, always @ ..] if matches!(always, [] | ["always"]) => {
            let about = fleet::About { name: name.to_string(), ask: always.is_empty(), ..Default::default() };
            println!("{}", invite::computer(&operator::load()?, about, None).await?.link);
            Ok(())
        }
        ["devices"] => print(operator::devices(&operator::load()?).await),
        // Read from stdin: arguments are visible to other programs, and the target may be a secret code.
        ["call"] => {
            let call: Call = serde_json::from_reader(std::io::stdin())?;
            print(operator::call(&operator::load()?, &call.target, &call.request).await)
        }
        ["diag", check] => print(exec::execute(exec::Request::Diagnose { check: check.to_string() })),
        _ => Err(USAGE.into()),
    }
}

fn print(v: Res<Value>) -> Res<()> {
    println!("{}", v?);
    Ok(())
}
