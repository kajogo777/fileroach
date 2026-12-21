//! Dispatch on the first argument. Provider help and validation share the same Clap parser.
use super::{Peer, Ssh, Vercel, store, transport};
use anyhow::{Context, Result, bail, ensure};
use clap::{Arg, Args, Command, FromArgMatches, error::ErrorKind};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

pub const HELP: &str = "Peers
  ssh://user@host/path          SSH
  vercel-sandbox://name/path    Vercel Sandbox (requires --scope TEAM --project PROJECT)

Stores
  s3://bucket                   Amazon S3 (use --region or set AWS_REGION)
  vercel-blob://store_ID        Private Vercel Blob

Common options
  --config FILE  Use this fileroach.toml file
  --root NAME    Name a paired root or select a receiving root
  --json         Write structured output
  -h, --help     Show help

Put the URL first. Append --help to a URL or scheme for flags and setup commands.
  fileroach bootstrap ssh:// --help
  fileroach bootstrap vercel-sandbox:// --help
  fileroach bootstrap s3:// --help
  fileroach bootstrap vercel-blob:// --help";

#[derive(Args)]
struct S3 {
    /// AWS region. Defaults to AWS_REGION or AWS_DEFAULT_REGION.
    #[arg(long)]
    region: Option<String>,
    #[command(flatten)]
    store: store::Options,
}

enum Target {
    Peer(Peer),
    Store {
        url: String,
        region: Option<String>,
        options: store::Options,
    },
}

pub fn run(args: Vec<OsString>, explicit: Option<&Path>) -> Result<()> {
    let (target, config) = match parse(&args, explicit) {
        Ok(parsed) => parsed,
        Err(error) => {
            if let Some(help) = error.downcast_ref::<clap::Error>()
                && help.kind() == ErrorKind::DisplayHelp
            {
                help.print()?;
                return Ok(());
            }
            return Err(clap::Error::raw(ErrorKind::ValueValidation, format!("{error:#}")).into());
        }
    };
    match target {
        Target::Peer(peer) => peer.run(config.as_deref()),
        Target::Store {
            url,
            region,
            options,
        } => options.run(config.as_deref(), &url, region.as_deref()),
    }
}

fn parse(args: &[OsString], explicit: Option<&Path>) -> Result<(Target, Option<PathBuf>)> {
    let first = args
        .first()
        .and_then(|a| a.to_str())
        .context("expected a bootstrap URL")?;
    // Keep v0.8.0 shell scripts working. Legacy paths are literal, never URL decoded.
    let (scheme, args, legacy) = match first {
        "ssh" => ("ssh", &args[1..], true),
        "vercel" => ("vercel-sandbox", &args[1..], true),
        _ => (first.split_once("://").map_or("", |(s, _)| s), args, false),
    };
    let help = format!("fileroach bootstrap {scheme}:// --help");
    let base = Command::new("fileroach bootstrap")
        .no_binary_name(true)
        .arg(
            Arg::new("config")
                .long("config")
                .value_name("FILE")
                .value_parser(clap::value_parser!(PathBuf))
                .help("Use this fileroach.toml file"),
        );
    let base = base.arg(Arg::new("url").required(true).value_name("URL").hide(true));
    let mut cmd = match scheme {
        "ssh" => Ssh::augment_args(base)
            .override_usage("fileroach bootstrap ssh://[USER@]HOST/PATH [OPTIONS]")
            .about("Pair a peer over SSH. Verify the host key and create the remote directory first.")
            .after_help("  fileroach bootstrap ssh://dev@buildbox/work/api\n\nUse %20 for spaces, %23 for #, %3F for ? and %25 for a literal %."),
        "vercel-sandbox" => Vercel::augment_args(base)
            .override_usage("fileroach bootstrap vercel-sandbox://NAME/PATH --scope TEAM --project PROJECT [OPTIONS]")
            .about("Pair a peer in an existing Vercel Sandbox. Sign in with the Sandbox CLI first.")
            .after_help("  fileroach bootstrap vercel-sandbox://build/work/api --scope my-team --project my-app\n\nUse %20 for spaces, %23 for #, %3F for ? and %25 for a literal %."),
        "s3" => S3::augment_args(base)
            .override_usage("fileroach bootstrap s3://BUCKET [OPTIONS]")
            .about("Select a private Amazon S3 store for a receiving root.")
            .after_help(format!("{}\n\n{}\n\n{}", store::LIMITS, store::NOTES, store::S3)),
        "vercel-blob" => store::Options::augment_args(base)
            .override_usage("fileroach bootstrap vercel-blob://STORE_ID [OPTIONS]")
            .about("Select an existing private Vercel Blob store. Bootstrap never changes access.")
            .after_help(format!("{}\n\n{}\n\n{}", store::LIMITS, store::NOTES, store::VERCEL)),
        _ => bail!("expected ssh://, vercel-sandbox://, s3:// or vercel-blob://. Run fileroach bootstrap --help"),
    };
    if legacy && scheme == "vercel-sandbox" {
        cmd = cmd.arg(
            Arg::new("remote-dir")
                .long("remote-dir")
                .value_name("DIR")
                .required(true)
                .value_parser(clap::value_parser!(PathBuf)),
        );
    }
    let mut m = match cmd.try_get_matches_from(args) {
        Ok(matches) => matches,
        Err(err) if err.kind() == ErrorKind::DisplayHelp => return Err(err.into()),
        Err(err) => {
            let flag = err
                .get(clap::error::ContextKind::InvalidArg)
                .map(|v| v.to_string())
                .unwrap_or_default();
            let hint = match (scheme, flag.as_str()) {
                ("s3" | "vercel-blob", "--peer") => "Use --root NAME to select a receiving root. ",
                ("vercel-blob", "--access") => {
                    "Use an existing private store. Remove --access private. "
                }
                ("ssh" | "vercel-sandbox", "--remote-dir") => {
                    "Put the remote directory in the URL. "
                }
                _ => "",
            };
            if err.kind() == ErrorKind::UnknownArgument && !flag.is_empty() {
                bail!("{flag} is not supported for {scheme}://. {hint}Run {help}");
            }
            let message = err.to_string();
            let detail = message
                .split("\n\n")
                .next()
                .unwrap_or_default()
                .trim_start_matches("error: ");
            bail!("{detail}\nRun {help}");
        }
    };
    let config = m.remove_one::<PathBuf>("config");
    ensure!(
        explicit.is_none() || config.is_none(),
        "pass --config only once"
    );
    let url = m.remove_one::<String>("url").context("missing URL")?;
    let target = match scheme {
        "ssh" => {
            let options = Ssh::from_arg_matches_mut(&mut m)?;
            let remote = if legacy {
                url
            } else {
                let (host, path) = peer_url(&url)?;
                format!("{host}:{path}")
            };
            let (host, dir) = remote
                .split_once(":/")
                .context("use ssh://user@host/path")?;
            transport::validate_ssh_root(&format!("/{dir}"))?;
            let (_, ssh_port, _) =
                transport::ssh_forward_target(&format!("{host}/{}", options.port))?;
            ensure!(ssh_port != Some(0), "SSH port must be nonzero");
            Target::Peer(Peer::Ssh { remote, options })
        }
        "vercel-sandbox" => {
            let options = Vercel::from_arg_matches_mut(&mut m)?;
            let (sandbox, remote_dir) = if legacy {
                (
                    url,
                    m.remove_one::<PathBuf>("remote-dir")
                        .context("missing remote directory")?,
                )
            } else {
                let (name, path) = peer_url(&url)?;
                (name.to_owned(), PathBuf::from(path))
            };
            ensure!(remote_dir.is_absolute(), "use an absolute remote directory");
            ensure!(
                !options.scope.trim().is_empty() && !options.project.trim().is_empty(),
                "supply --scope TEAM and --project PROJECT"
            );
            ensure!(
                !sandbox.is_empty()
                    && !sandbox.starts_with('-')
                    && sandbox
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
                "invalid Vercel Sandbox name or ID"
            );
            Target::Peer(Peer::Vercel {
                sandbox,
                remote_dir,
                options,
            })
        }
        "s3" => {
            let S3 {
                store: options,
                region,
            } = S3::from_arg_matches_mut(&mut m)?;
            Target::Store {
                url,
                region,
                options,
            }
        }
        "vercel-blob" => Target::Store {
            url,
            region: None,
            options: store::Options::from_arg_matches_mut(&mut m)?,
        },
        _ => unreachable!(),
    };
    if let Target::Store { url, region, .. } = &target {
        super::native::Config::validate_store(url, region.as_deref())
            .with_context(|| format!("invalid store URL or region. Run {help}"))?;
    }
    Ok((target, config.or_else(|| explicit.map(Path::to_owned))))
}

fn peer_url(url: &str) -> Result<(&str, String)> {
    let (scheme, rest) = url.split_once("://").context("missing URL scheme")?;
    let (name, path) = rest.split_once('/').with_context(|| {
        format!("include the remote directory in {scheme}://HOST/path. Run fileroach bootstrap {scheme}:// --help")
    })?;
    ensure!(
        !name.is_empty() && !url.contains(['?', '#']),
        "expected a peer name and path. Encode ? as %3F and # as %23"
    );
    // Reject malformed escapes instead of pairing a subtly different directory.
    let mut bytes = path.bytes();
    let mut decoded = vec![b'/'];
    while let Some(b) = bytes.next() {
        if b != b'%' {
            decoded.push(b);
            continue;
        }
        let mut digit = || {
            bytes
                .next()
                .and_then(|b| (b as char).to_digit(16))
                .context("invalid path escape. Encode a literal % as %25")
        };
        let byte = (digit()? * 16 + digit()?) as u8;
        ensure!(byte != b'/', "use / for path separators");
        decoded.push(byte);
    }
    let path = String::from_utf8(decoded).context("remote path must be UTF-8")?;
    ensure!(
        !path.chars().any(char::is_control),
        "invalid control character in path"
    );
    transport::validate_ssh_root(&path)?;
    Ok((name, path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_args(args: &[&str]) -> Result<(Target, Option<PathBuf>)> {
        parse(&args.iter().map(OsString::from).collect::<Vec<_>>(), None)
    }

    #[test]
    fn decode_only_the_peer_path_once() {
        let (Target::Peer(Peer::Ssh { remote, options }), config) = parse_args(&[
            "ssh://dev@Runner:2222/work/O%27Brien%20%23%3f%2520",
            "--port",
            "5555",
            "--config",
            "pair.toml",
        ])
        .unwrap() else {
            panic!()
        };
        assert_eq!(remote, "dev@Runner:2222:/work/O'Brien #?%20");
        assert_eq!(options.port, 5555);
        assert_eq!(config.as_deref(), Some(Path::new("pair.toml")));
        let (
            Target::Peer(Peer::Vercel {
                sandbox,
                remote_dir,
                ..
            }),
            _,
        ) = parse_args(&[
            "vercel-sandbox://sbx_AbC/work/a+b%20c",
            "--scope",
            "team",
            "--project",
            "app",
        ])
        .unwrap()
        else {
            panic!()
        };
        assert_eq!(sandbox, "sbx_AbC");
        assert_eq!(remote_dir, Path::new("/work/a+b c"));
        let (Target::Store { url, .. }, _) = parse_args(&["vercel-blob://store_AbC"]).unwrap()
        else {
            panic!()
        };
        assert_eq!(url, "vercel-blob://store_AbC");
    }

    #[test]
    fn legacy_peer_directories_stay_literal() {
        let (Target::Peer(Peer::Ssh { remote, .. }), _) =
            parse_args(&["ssh", "dev@box:/work%20#literal"]).unwrap()
        else {
            panic!()
        };
        assert_eq!(remote, "dev@box:/work%20#literal");
        let (Target::Peer(Peer::Vercel { remote_dir, .. }), _) = parse_args(&[
            "vercel",
            "build",
            "--scope",
            "team",
            "--project",
            "app",
            "--remote-dir",
            "/work%20#literal",
        ])
        .unwrap() else {
            panic!()
        };
        assert_eq!(remote_dir, Path::new("/work%20#literal"));
    }

    #[test]
    fn reject_ambiguous_or_invalid_urls() {
        for url in [
            "ssh://box",
            "ssh://box/",
            "ssh://box/a?b",
            "ssh://box/a#b",
            "ssh://box/%",
            "ssh://box/%2f",
            "ssh://box/%FF",
            "ssh://box/%0A",
            "ssh://box/a%09b",
            "ssh://box/a/%2e%2E/b",
            "ssh://box:0/work",
            "ssh://user:pass@host/work",
            "s3://bucket/path",
            "vercel-blob://store_",
            "vercel://build/work",
            "store",
        ] {
            assert!(parse_args(&[url]).is_err(), "{url}");
        }
    }
}
