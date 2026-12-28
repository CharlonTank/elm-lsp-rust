//! How whoever starts the server wants it

use crate::service;

/// Between two paths in one value
const DELIMITER: char = if cfg!(windows) { ';' } else { ':' };

#[derive(Debug, Default)]
pub(super) struct Options {
    /// Where the server listens, for one that is reached over HTTP
    pub http: Option<Address>,
    pub reads_only: bool,
    /// Whether a refactoring is asked about before it is written
    pub asks: bool,
    /// Whether to end at once where the working directory holds no Elm project
    pub needs_project: bool,
    pub service: service::Options,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Address {
    pub host: String,
    pub port: u16,
}

pub(super) fn usage() -> String {
    format!(
        r#"Usage: elm_lsp mcp [options]

Serves the Elm tools over MCP.

  --stdio              Serve over stdio (default)
  --http               Serve over streamable HTTP at /mcp
  --host <host>        HTTP bind address (default 127.0.0.1, or MCP_HOST)
  --port <port>        HTTP port (default 3333, or MCP_PORT)
  --read-only          Offer only the read-only actions
  --ask                Ask before a refactoring is written: it goes into a draft, whose open
                       questions come back to the agent, and the files change once they are
                       answered and the project compiles
  --project-tools      Take the compiler and elm-format from a project's node_modules/.bin
                       when they are there. Only for projects you trust: it lets a
                       repository choose the program that diagnostics and formatting run
  --build-memory <GB>  Start the compiler only while the machine has this much memory available
  --no-migrations <paths>
                       Refuse the refactorings that affect values which Lamdera keeps or sends,
                       in the projects whose path starts with one of these, split by "{DELIMITER}"
  --elm-projects-only  Exit at once unless the working directory holds an Elm project
  --help               Show this text"#
    )
}

impl Options {
    /// Those of a command line, or `None` where it asks for help. `variable` has those of
    /// the environment.
    pub(super) fn read(
        arguments: &[String],
        variable: impl Fn(&str) -> Option<String>,
    ) -> Result<Option<Self>, String> {
        let mut options = Self::default();
        let (mut over_http, mut over_stdio) = (false, false);
        let (mut host, mut port) = (None, None);
        let mut rest = arguments.iter();
        while let Some(argument) = rest.next() {
            let mut value = || match rest.next().filter(|value| !value.starts_with('-')) {
                Some(value) => Ok(value.clone()),
                None => Err(format!("{argument} needs a value")),
            };
            match argument.as_str() {
                "--help" | "-h" => return Ok(None),
                "--stdio" => over_stdio = true,
                "--http" => over_http = true,
                "--read-only" => options.reads_only = true,
                "--ask" => options.asks = true,
                "--project-tools" => options.service.project_tools = true,
                "--elm-projects-only" => options.needs_project = true,
                "--host" => host = Some(value()?),
                "--port" => port = Some(value()?),
                "--build-memory" => {
                    let given = value()?;
                    let memory = given.parse().ok();
                    let memory = memory.filter(|it: &f64| it.is_finite() && *it >= 0.0);
                    options.service.build_memory =
                        memory.ok_or_else(|| format!("Invalid number of gigabytes: {given}"))?;
                }
                "--no-migrations" => {
                    let given = value()?;
                    let paths = given.split(DELIMITER).filter(|path| !path.is_empty());
                    options.service.no_migrations = paths.map(str::to_string).collect();
                }
                _ => return Err(format!("Unknown option \"{argument}\"")),
            }
        }
        if over_http && over_stdio {
            return Err("Choose either --http or --stdio (not both).".to_string());
        }
        let by_variable = || variable("MCP_TRANSPORT").as_deref() == Some("http");
        if !over_http && (over_stdio || !by_variable()) {
            let of_http = [("--host", &host), ("--port", &port)];
            let given = of_http.iter().filter(|(_, value)| value.is_some());
            let given: Vec<&str> = given.map(|(name, _)| *name).collect();
            return match given.is_empty() {
                true => Ok(Some(options)),
                false => Err(format!(
                    "{} can only be used with --http",
                    given.join(" and ")
                )),
            };
        }
        let given = |value: Option<String>, name: &str, usual: &str| {
            let value = value.or_else(|| variable(name).filter(|value| !value.is_empty()));
            value.unwrap_or_else(|| usual.to_string())
        };
        let port = given(port, "MCP_PORT", "3333");
        let number = port.parse().ok().filter(|port| *port > 0);
        options.http = Some(Address {
            host: given(host, "MCP_HOST", "127.0.0.1"),
            port: number.ok_or_else(|| format!("Invalid port: {port}"))?,
        });
        Ok(Some(options))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(line: &str, variables: &[(&str, &str)]) -> Result<Option<Options>, String> {
        let arguments: Vec<String> = line.split_whitespace().map(str::to_string).collect();
        Options::read(&arguments, |name| {
            let found = variables.iter().find(|(known, _)| *known == name);
            found.map(|(_, value)| value.to_string())
        })
    }

    #[test]
    fn a_command_line_says_how_to_serve() {
        let options = read("", &[]).unwrap().unwrap();
        assert!(options.http.is_none() && !options.reads_only && !options.needs_project);
        assert!(!options.asks && read("--ask", &[]).unwrap().unwrap().asks);
        let roots = std::env::join_paths(["/a", "/b"]).unwrap();
        let line = "--http --port 4000 --build-memory 1.5 --project-tools --no-migrations";
        let line = format!("{line} {}", roots.display());
        let options = read(&line, &[("MCP_HOST", "::1")]).unwrap().unwrap();
        let (host, port) = ("::1".to_string(), 4000);
        assert_eq!(options.http, Some(Address { host, port }));
        assert_eq!(options.service.build_memory, 1.5);
        assert_eq!(options.service.no_migrations, ["/a", "/b"]);
        assert!(options.service.project_tools);
        let options = read("", &[("MCP_TRANSPORT", "http")]).unwrap().unwrap();
        assert_eq!(options.http.unwrap().port, 3333);
        let options = read("--stdio", &[("MCP_TRANSPORT", "http")]);
        assert!(options.unwrap().unwrap().http.is_none());
        assert!(read("--http --help", &[]).unwrap().is_none());
    }

    #[test]
    fn a_command_line_that_makes_no_sense_is_refused() {
        for (line, reason) in [
            (
                "--http --stdio",
                "Choose either --http or --stdio (not both).",
            ),
            (
                "--port 1 --host a",
                "--host and --port can only be used with --http",
            ),
            ("--http --port", "--port needs a value"),
            ("--http --port --host", "--port needs a value"),
            ("--http --port 0", "Invalid port: 0"),
            ("--http --port 70000", "Invalid port: 70000"),
            ("--build-memory much", "Invalid number of gigabytes: much"),
            ("--quiet", "Unknown option \"--quiet\""),
        ] {
            assert_eq!(read(line, &[]).unwrap_err(), reason);
        }
    }
}
