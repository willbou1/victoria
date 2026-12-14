use anyhow::{Context, Result};
use directories::{BaseDirs, UserDirs};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tokio::fs;

use crate::libvictoria::types::*;

#[derive(Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct AppConfig {
    pub download_path: PathBuf,
    pub data_path: PathBuf,

    pub bit_torrent: BitTorrentConfig,
    pub dht: DHTConfig,
}

impl Default for AppConfig {
    fn default() -> Self {
        let base_dirs = BaseDirs::new();
        let user_dirs = UserDirs::new();

        Self {
            data_path: base_dirs
                .map(|dirs| dirs.data_dir().join("victoria").join("torrents"))
                .unwrap_or_else(|| PathBuf::from("./victoria/torrents")),

            download_path: user_dirs
                .and_then(|dirs| dirs.download_dir().map(|p| p.join("victoria")))
                .unwrap_or_else(|| PathBuf::from("./victoria/downloads")),

            bit_torrent: BitTorrentConfig::default(),
            dht: DHTConfig::default(),
        }
    }
}

impl AppConfig {
    pub async fn read() -> Result<Self> {
        let config_path = BaseDirs::new()
            .map(|dirs| dirs.config_dir().join("victoria").join("config.toml"))
            .unwrap_or_else(|| PathBuf::from("./victoria/config.toml"));
        fs::create_dir_all(&config_path.parent().unwrap()).await?;
        if !fs::try_exists(&config_path).await? {
            return Ok(AppConfig::default());
        }
        let config_buffer = fs::read_to_string(config_path).await?;
        let config = toml::from_str(&config_buffer)?;
        Ok(config)
    }

    pub async fn write(&self) -> Result<()> {
        let config_path = BaseDirs::new()
            .context("Can't get base directories")?
            .config_dir()
            .join("victoria")
            .join("config.toml");
        let config_buffer = toml::to_string(self)?;
        fs::write(&config_path, config_buffer).await?;
        Ok(())
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct BitTorrentConfig {
    pub id: String,
    pub port: u16,
    pub connection_cap: usize,
    pub discovery_cap: usize,
}

impl Default for BitTorrentConfig {
    fn default() -> Self {
        Self {
            id: PeerId::random().to_string(),
            port: 6881,
            connection_cap: 10,
            discovery_cap: 100,
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct DHTConfig {
    pub id: String,
    pub port: u16,
    pub bootstrap_nodes: Vec<DHTConfigNode>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct DHTConfigNode {
    pub host: String,
    pub port: u16,
}

impl Default for DHTConfig {
    fn default() -> Self {
        Self {
            id: NodeId::random().to_string(),
            port: 6881,
            bootstrap_nodes: vec![
                DHTConfigNode {
                    host: String::from("router.utorrent.com"),
                    port: 6881,
                },
                DHTConfigNode {
                    host: String::from("router.bittorrent.com"),
                    port: 6881,
                },
                DHTConfigNode {
                    host: String::from("router.bitcomet.com"),
                    port: 6881,
                },
                DHTConfigNode {
                    host: String::from("router.magnets.im"),
                    port: 6881,
                },
                DHTConfigNode {
                    host: String::from("router.silotis.us"),
                    port: 6881,
                },
                DHTConfigNode {
                    host: String::from("dht.libtorrent.org"),
                    port: 25401,
                },
                DHTConfigNode {
                    host: String::from("dht.aelitis.com"),
                    port: 6881,
                },
            ],
        }
    }
}
