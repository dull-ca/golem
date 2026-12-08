#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};

use emet::secrets::SecretOptions;
use tempfile::TempDir;

const FLEET_KEY: &str = "00112233445566778899aabbccddeeff\
                         00112233445566778899aabbccddeeff\
                         ffeeddccbbaa99887766554433221100\
                         ffeeddccbbaa99887766554433221100";

pub struct Project {
    root: TempDir,
}

impl Project {
    pub fn new() -> Project {
        Project {
            root: tempfile::tempdir().unwrap(),
        }
    }

    pub fn declaring(declarations: &str, dotenv: &str) -> Project {
        let project = Project::new();
        project.write(
            "secretspec.toml",
            &format!(
                "[project]\nname = \"emet-test\"\nrevision = \"1.0\"\nrequire_reason = false\n\n\
                 [profiles.default]\n{declarations}"
            ),
        );
        project.write(".env", dotenv);
        project.write("fleet.key", FLEET_KEY);
        project
    }

    pub fn root(&self) -> &Path {
        self.root.path()
    }

    pub fn write(&self, rel: &str, contents: &str) -> PathBuf {
        let path = self.root().join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, contents).unwrap();
        path
    }

    pub fn options(&self) -> SecretOptions {
        SecretOptions {
            key_file: Some(self.root().join("fleet.key")),
            provider: Some("dotenv".to_string()),
            profile: Some("default".to_string()),
        }
    }
}
