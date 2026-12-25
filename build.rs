//! The migrations are built into the server. Without this, Cargo wouldn't notice a new one.

fn main() {
    println!("cargo:rerun-if-changed=migrations");
}
