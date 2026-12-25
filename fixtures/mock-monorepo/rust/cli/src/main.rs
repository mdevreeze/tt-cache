use clap::Parser;
use mock_core::{delayed_norm, to_json, Point};

#[derive(Parser)]
struct Args {
    x: f64,
    y: f64,
}

#[tokio::main]
async fn main() {
    let a = Args::parse();
    let p = Point { x: a.x, y: a.y };
    println!("{}", to_json(&p));
    println!("{}", delayed_norm(p).await);
}
