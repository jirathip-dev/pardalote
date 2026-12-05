//! The `pard` binary.

use std::env;
use std::error::Error;
use std::path::PathBuf;

use pard::acp::{self, Pard};
use pard::store::Store;
use pard_model::catalog::Catalog;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    let home = match env::var_os("PARD_HOME") {
        Some(home) => PathBuf::from(home),
        None => {
            PathBuf::from(env::var_os("HOME").ok_or("pard: neither PARD_HOME nor HOME is set")?)
                .join(".local/share/pard")
        }
    };
    let catalog = Catalog::load(&home.join("providers"))?;
    let store = Store::open(home.join("sessions"))?;
    let first_model = env::var("PARD_MODEL").ok().filter(|m| !m.is_empty());
    acp::serve(Pard::new(catalog, store, first_model)).await?;
    Ok(())
}
