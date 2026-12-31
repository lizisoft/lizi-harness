//! Offline bridge for the isolated revision transport driver.
fn main() -> anyhow::Result<()> {
    let cfg: lizi_store::HarnessConfig = serde_json::from_reader(std::io::stdin().lock())?;
    println!("{}", lizi_web::document_transport(&cfg)?);
    Ok(())
}
