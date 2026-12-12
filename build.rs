fn main() {
    // Re-run the embed derive when Vite creates the directory or changes hashed assets.
    println!("cargo:rerun-if-changed=web/dist");
}
