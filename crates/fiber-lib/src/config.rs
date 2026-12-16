use std::path::PathBuf;

#[cfg(not(target_arch = "wasm32"))]
use crate::CchConfig;
#[cfg(not(target_arch = "wasm32"))]
use crate::LspConfig;
use crate::{ckb::CkbConfig, rpc::config::RpcConfig, FiberConfig};
use clap::Parser;
use clap_serde_derive::ClapSerde;
use serde::Deserialize;
use serde::Serialize;

#[derive(Debug)]
pub struct Config {
    // fiber config, None represents that we should not run fiber service
    pub fiber: Option<FiberConfig>,
    // fiber config saved when the fiber service is not enabled,
    // so other services (e.g. CCH) can still read store_path and currency
    pub disabled_fiber: Option<FiberConfig>,
    // cch config, None represents that we should not run cch service
    #[cfg(not(target_arch = "wasm32"))]
    pub cch: Option<CchConfig>,
    // lsp config, None represents that we should not run the hosted LSP service
    #[cfg(not(target_arch = "wasm32"))]
    pub lsp: Option<LspConfig>,
    // rpc server config, None represents that we should not run rpc service
    pub rpc: Option<RpcConfig>,
    // ckb actor config, None represents that we should not run ckb actor
    pub ckb: Option<CkbConfig>,
    pub base_dir: PathBuf,
    /// When true, validate the database and exit without starting services.
    pub check_validate: bool,
    /// Restorage path, restore database from a backup file and exit.
    pub restore: Option<PathBuf>,
}

impl Config {
    /// Returns the fiber config regardless of whether the fiber service is enabled.
    pub fn parsed_fiber(&self) -> Option<&FiberConfig> {
        self.fiber.as_ref().or(self.disabled_fiber.as_ref())
    }
}

pub(crate) fn validate_jit_udt_whitelist(
    fiber: &FiberConfig,
    ckb: &CkbConfig,
    services: &[Service],
) -> std::result::Result<(), String> {
    if !services.contains(&Service::FIBER) || !services.contains(&Service::CkbChain) {
        return Ok(());
    }
    let Some(script) = fiber.jit_udt_type_script() else {
        return Ok(());
    };
    let whitelisted = ckb.udt_whitelist.as_ref().is_some_and(|wl| {
        crate::ckb::config::UdtCfgInfosExt::find_matching_udt(wl, &script).is_some()
    });
    if !whitelisted {
        return Err(
            "invalid fiber-jit-udt-type-script: script must be configured in ckb.udt_whitelist"
                .to_string(),
        );
    }
    Ok(())
}

#[derive(Serialize, Deserialize, Parser, Copy, Clone, Debug, PartialEq)]
pub enum Service {
    #[serde(alias = "fiber", alias = "FIBER")]
    FIBER,
    #[cfg(not(target_arch = "wasm32"))]
    #[serde(alias = "cch", alias = "CCH")]
    CCH,
    #[cfg(not(target_arch = "wasm32"))]
    #[serde(alias = "lsp", alias = "LSP")]
    LSP,
    #[serde(alias = "rpc", alias = "RPC")]
    RPC,
    #[serde(alias = "ckb", alias = "CKB")]
    CkbChain,
}

#[derive(Deserialize)]
struct SerializedConfig {
    services: Option<Vec<Service>>,
    fiber: Option<<FiberConfig as ClapSerde>::Opt>,
    #[cfg(not(target_arch = "wasm32"))]
    cch: Option<<CchConfig as ClapSerde>::Opt>,
    #[cfg(not(target_arch = "wasm32"))]
    lsp: Option<<LspConfig as ClapSerde>::Opt>,
    rpc: Option<<RpcConfig as ClapSerde>::Opt>,
    ckb: Option<<CkbConfig as ClapSerde>::Opt>,
}
#[cfg(not(target_arch = "wasm32"))]
pub mod native {
    const DEFAULT_CONFIG_FILE_NAME: &str = "config.yml";
    const DEFAULT_FIBER_DIR_NAME: &str = "fiber";
    const DEFAULT_CCH_DIR_NAME: &str = "cch";
    const DEFAULT_LSP_DIR_NAME: &str = "lsp";
    use crate::config::SerializedConfig;
    use crate::config::Service;
    use std::{fs::File, io::BufReader, path::PathBuf, process::exit, str::FromStr};

    use clap::CommandFactory;
    use clap_serde_derive::{
        clap::{self, Parser},
        ClapSerde,
    };
    use home::home_dir;
    use tracing::error;

    use crate::{ckb::CkbConfig, rpc::config::RpcConfig, CchConfig, FiberConfig, LspConfig};

    use super::Config;
    fn get_default_base_dir() -> PathBuf {
        let mut path = home_dir().expect("get home directory");
        path.push(".fiber-node");
        path
    }

    fn get_default_config_file() -> PathBuf {
        let mut path = get_default_base_dir();
        path.push(DEFAULT_CONFIG_FILE_NAME);
        path
    }

    #[derive(Parser)]
    #[command(author,
    version = format!("Fiber v{} ({} {})",
        env!("CARGO_PKG_VERSION"),
        option_env!("GIT_COMMIT_HASH").unwrap_or("unknown"),
        option_env!("GIT_COMMIT_DATE").unwrap_or("unknown")),
    about)]
    struct Args {
        // We want to differentiate between when it is a user-set value or it is the default value.
        // If the user has not set default value but set `base_dir` instead then we will use `config.yml`,
        // under base dir.
        /// config file
        #[arg(short, long = "config", help = format!("config file [default: {:?} or $BASE_DIR/config.yml]", get_default_config_file()))]
        config_file: Option<std::path::PathBuf>,

        /// base directory
        #[arg(short = 'd', long = "dir", help = format!("base directory for all [default: {:?}]", get_default_base_dir()))]
        base_dir: Option<std::path::PathBuf>,

        /// services to run (can be any of `ckb`, separated by `,`)
        #[arg(short, long, value_parser, num_args = 0.., value_delimiter = ',')]
        services: Vec<Service>,

        /// Run database validation and exit
        #[arg(long, default_value_t = false)]
        check_validate: bool,

        /// Restore database from a backup file and exit
        #[arg(long = "restore", value_name = "BACKUP_PATH")]
        restore: Option<std::path::PathBuf>,

        /// config for fiber network
        #[command(flatten)]
        pub fiber: <FiberConfig as ClapSerde>::Opt,

        /// config for cch (cross chain hub)
        #[command(flatten)]
        pub cch: <CchConfig as ClapSerde>::Opt,

        /// config for the hosted LSP service
        #[command(flatten)]
        pub lsp: <LspConfig as ClapSerde>::Opt,

        /// config for rpc
        #[command(flatten)]
        pub rpc: <RpcConfig as ClapSerde>::Opt,

        /// config for ckb
        #[command(flatten)]
        pub ckb: <CkbConfig as ClapSerde>::Opt,
    }

    impl FromStr for Service {
        type Err = String;
        fn from_str(s: &str) -> Result<Self, Self::Err> {
            match s {
                "fiber" | "FIBER" => Ok(Self::FIBER),
                "cch" | "CCH" => Ok(Self::CCH),
                "lsp" | "LSP" => Ok(Self::LSP),
                "rpc" | "RPC" => Ok(Self::RPC),
                "ckb" | "CKB" => Ok(Self::CkbChain),
                _ => Err(format!("invalid service {}", s)),
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn print_help_and_exit(code: i32) {
        use std::{io::IsTerminal, process::exit};
        if std::io::stdout().is_terminal() {
            let mut cmd = Args::command();
            cmd.print_help().expect("print help");
        }
        exit(code);
    }

    impl Config {
        pub fn parse() -> Self {
            // Parse whole args with clap
            let mut args = Args::parse();

            // Base directory for all things to be stored to disk
            let base_dir = args.base_dir.clone().unwrap_or(get_default_base_dir());
            let check_validate = args.check_validate;
            let restore = args.restore;

            // Get config file by
            // 1. Using the explicitly set command line argument `config`
            // 2. Prepending `config.yml` to the explicitly set command line argument `dir`
            // 3. Using the default `config.yml` file
            let config_file = args
                .config_file
                .or(args.base_dir.map(|x| x.join(DEFAULT_CONFIG_FILE_NAME)))
                .unwrap_or(get_default_config_file());

            let config_from_file = match File::open(config_file) {
                Ok(file) => {
                    let reader = BufReader::new(file);
                    match serde_yaml::from_reader::<_, SerializedConfig>(reader) {
                        Ok(config) => config,
                        Err(err) => {
                            error!("Failed to parse config file: {}", err);
                            exit(1);
                        }
                    }
                }
                Err(err) => {
                    error!("Failed to read config file: {}", err);
                    exit(1);
                }
            };

            // Services to run can be passed from
            // 1. command line
            // 2. config file
            // If command line arguments contain services, then don't read config file
            // for services to run any more, otherwise use config file for that.
            let services = if args.services.is_empty() {
                config_from_file.services.clone().unwrap_or_default()
            } else {
                args.services
            };

            if services.is_empty() && !check_validate {
                error!("Must run at least one service. Specifying services to run by command line or config file.");
                print_help_and_exit(1);
            };

            // Set default fiber/ckb base directory. These may be overridden by values explicitly set by the user.
            args.fiber.base_dir = Some(Some(base_dir.join(DEFAULT_FIBER_DIR_NAME)));
            args.ckb.base_dir = Some(Some(base_dir.join(crate::ckb::DEFAULT_CKB_BASE_DIR_NAME)));
            args.cch.base_dir = Some(Some(base_dir.join(DEFAULT_CCH_DIR_NAME)));
            args.lsp.base_dir = Some(Some(base_dir.join(DEFAULT_LSP_DIR_NAME)));

            let (fiber, cch, lsp, rpc, ckb) = {
                let SerializedConfig {
                    services: _,
                    fiber,
                    cch,
                    lsp,
                    rpc,
                    ckb,
                } = config_from_file;
                (
                    // Successfully read config file, merging these options with the default ones.
                    fiber.map(|c| FiberConfig::from(c).merge(&mut args.fiber)),
                    cch.map(|c| CchConfig::from(c).merge(&mut args.cch)),
                    lsp.map(|c| LspConfig::from(c).merge(&mut args.lsp)),
                    rpc.map(|c| RpcConfig::from(c).merge(&mut args.rpc)),
                    ckb.map(|c| CkbConfig::from(c).merge(&mut args.ckb)),
                )
            };
            let (fiber, cch, lsp, rpc, ckb) = (
                fiber.unwrap_or(FiberConfig::from(&mut args.fiber)),
                cch.unwrap_or(CchConfig::from(&mut args.cch)),
                lsp.unwrap_or(LspConfig::from(&mut args.lsp)),
                rpc.unwrap_or(RpcConfig::from(&mut args.rpc)),
                ckb.unwrap_or(CkbConfig::from(&mut args.ckb)),
            );

            if let Err(err) = fiber
                .validate()
                .and_then(|()| super::validate_jit_udt_whitelist(&fiber, &ckb, &services))
            {
                error!("invalid fiber config: {err}");
                exit(1);
            }

            let (fiber, disabled_fiber) = if services.contains(&Service::FIBER) {
                (Some(fiber), None)
            } else {
                (None, Some(fiber))
            };
            let cch = services.contains(&Service::CCH).then_some(cch);
            let lsp = services.contains(&Service::LSP).then_some(lsp);
            let rpc = services.contains(&Service::RPC).then_some(rpc);
            let ckb = services.contains(&Service::CkbChain).then_some(ckb);

            Self {
                fiber,
                disabled_fiber,
                cch,
                lsp,
                rpc,
                ckb,
                base_dir,
                check_validate,
                restore,
            }
        }
    }
}
#[cfg(target_arch = "wasm32")]
mod wasm {
    use std::{path::PathBuf, str::FromStr};

    use crate::{ckb::CkbConfig, rpc::config::RpcConfig, FiberConfig};

    use super::{Config, SerializedConfig, Service};
    impl Config {
        pub fn parse_from_str(
            config: impl AsRef<str>,
            database_prefix: Option<String>,
        ) -> std::result::Result<Self, String> {
            let database_prefix = database_prefix.unwrap_or("/wasm".to_string());
            let mut config_from_file = serde_yaml::from_str::<SerializedConfig>(config.as_ref())
                .map_err(|err| format!("invalid config file format: {err}"))?;
            if let Some(ref mut ckb) = config_from_file.ckb {
                ckb.base_dir = Some(Some(PathBuf::from_str(&database_prefix).unwrap()));
            }
            if let Some(ref mut fiber) = config_from_file.fiber {
                fiber.base_dir = Some(Some(PathBuf::from_str(&database_prefix).unwrap()));
            }

            // Services to run can be passed from
            // 1. command line
            // 2. config file
            // If command line arguments contain services, then don't read config file
            // for services to run any more, otherwise use config file for that.
            let services = config_from_file.services.clone().unwrap_or_default();

            if services.is_empty() {
                return Err("Must run at least one service. Specifying services to run by command line or config file.".to_string());
            }

            let (fiber, rpc, ckb) = {
                let SerializedConfig {
                    fiber, rpc, ckb, ..
                } = config_from_file;
                (
                    fiber.unwrap_or_default(),
                    rpc.unwrap_or_default(),
                    ckb.unwrap_or_default(),
                )
            };

            let fiber_config = FiberConfig::from(fiber);
            let ckb_config = CkbConfig::from(ckb);
            fiber_config
                .validate()
                .and_then(|()| {
                    super::validate_jit_udt_whitelist(&fiber_config, &ckb_config, &services)
                })
                .map_err(|err| format!("invalid fiber config: {err}"))?;
            let fiber_config = Some(fiber_config);
            let (fiber, disabled_fiber) = if services.contains(&Service::FIBER) {
                (fiber_config, None)
            } else {
                (None, fiber_config)
            };
            let rpc = services
                .contains(&Service::RPC)
                .then_some(rpc)
                .map(RpcConfig::from);
            let ckb = services.contains(&Service::CkbChain).then_some(ckb_config);

            Ok(Self {
                fiber,
                disabled_fiber,
                #[cfg(not(target_arch = "wasm32"))]
                lsp: None,
                rpc,
                ckb,
                base_dir: PathBuf::from_str(&database_prefix).unwrap(),
                check_validate: false,
                restore: None,
            })
        }
    }
}
