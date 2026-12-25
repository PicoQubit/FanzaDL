use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use directories::BaseDirs;

const APP_DIR_NAME: &str = "FanzaDL";

#[derive(Debug, Clone)]
pub struct AppContext {
    data_dir: PathBuf,
    json_output: bool,
}

impl AppContext {
    pub fn new(custom_dir: Option<PathBuf>, json_output: bool) -> Result<Self> {
        let data_dir = match custom_dir {
            Some(dir) => dir,
            None => default_app_data_dir()?,
        };
        Ok(Self {
            data_dir,
            json_output,
        })
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn auth_file_path(&self) -> PathBuf {
        self.data_dir.join("auth.json")
    }

    pub fn json_output(&self) -> bool {
        self.json_output
    }
}

fn default_app_data_dir() -> Result<PathBuf> {
    let base_dirs = BaseDirs::new().context("Could not determine OS application data directory")?;
    Ok(base_dirs.data_dir().join(APP_DIR_NAME))
}
