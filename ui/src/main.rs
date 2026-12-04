use std::net::SocketAddr;

#[tokio::main]
async fn main() {
    let app = localwayback_ui::app();
    let addr = SocketAddr::from(([127, 0, 0, 1], 8421));
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("bind {addr}: {error}");
            std::process::exit(1);
        }
    };
    println!("LocalWayback UI preview: http://{addr}/");
    if let Err(error) = axum::serve(listener, app).await {
        eprintln!("server error: {error}");
        std::process::exit(1);
    }
}
