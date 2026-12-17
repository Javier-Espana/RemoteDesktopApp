use screenextend_common::protocol::InputEvent;
use screenextend_display::portal::PortalSession;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let p = PortalSession::start(1920, 1080).await?;
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    for (x, y) in [(0.0, 0.0), (0.5, 0.5), (1.0, 1.0), (0.25, 0.75)] {
        let r = p.inject(&InputEvent::MouseMoveAbsolute { x, y }).await;
        println!("abs ({x},{y}) -> {:?}", r.map_err(|e| e.to_string()));
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    }
    p.close().await;
    Ok(())
}
