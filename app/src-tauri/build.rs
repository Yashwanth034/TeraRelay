fn main() {
    println!("cargo:rerun-if-env-changed=TERARELAY_TELEGRAM_API_ID");
    println!("cargo:rerun-if-env-changed=TERARELAY_TELEGRAM_API_HASH");
    tauri_build::build()
}
