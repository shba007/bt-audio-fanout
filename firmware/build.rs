fn main() {
    // Links ESP-IDF and the C shims in `components/bt_shim` (see Cargo.toml).
    embuild::espidf::sysenv::output();
}
