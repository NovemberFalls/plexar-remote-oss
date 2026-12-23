#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let token = std::env::var("PLEXAR_HUB_TOKEN").unwrap_or_default();
    if token.len() < 32 {
        return Err("set PLEXAR_HUB_TOKEN to a random value of at least 32 characters".into());
    }
    let addr = std::env::args().nth(1).unwrap_or_else(|| "127.0.0.1:8787".into());
    let file = std::env::var("PLEXAR_HUB_FILE").unwrap_or_else(|_| "plexar-hub.json".into());
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    println!("hub listening on {addr}; put it behind an HTTPS proxy before exposing it");
    Ok(plexar_hub::serve(listener, &token, file.into()).await?)
}
