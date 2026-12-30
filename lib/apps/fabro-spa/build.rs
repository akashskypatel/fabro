fn main() {
    // rust-embed can track existing inputs, but a previous build may have
    // seen only .gitkeep. Watch both trees for new and removed asset names.
    println!("cargo:rerun-if-changed=assets");
    println!("cargo:rerun-if-changed=assets-v2");
}
