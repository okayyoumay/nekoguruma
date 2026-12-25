//! Prints the D-PDU API libraries registered on this machine.
//!
//! Run with: `cargo run -p iso22900-registry --example print_libraries`

use iso22900_registry::{RegistryError, RegistryViewMode, enumerate_pdu_libraries};

fn main() {
    let libs = match enumerate_pdu_libraries(RegistryViewMode::Native) {
        Ok(libs) => libs,
        Err(RegistryError::NotFound(_)) => {
            println!("No PDU libraries are registered on this system.");
            return;
        }
        Err(e) => panic!("Failed to enumerate PDU libraries: {e}"),
    };
    for lib in libs {
        println!("Short name: {}", lib.short_name);
        if let Some(desc) = &lib.description {
            println!("  Description: {desc}");
        }
        if let Some(supplier) = &lib.supplier_name {
            println!("  Supplier: {supplier}");
        }
        println!("  Library path: {}", lib.library_path.display());
        if let Some(mdf) = &lib.module_description_path {
            println!("  MDF path: {}", mdf.display());
        }
        if let Some(cdf) = &lib.cable_description_path {
            println!("  CDF path: {}", cdf.display());
        }
        println!();
    }
}
