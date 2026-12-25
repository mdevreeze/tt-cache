use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

pub fn to_json(p: &Point) -> String {
    serde_json::to_string(p).unwrap()
}

pub async fn delayed_norm(p: Point) -> f64 {
    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    (p.x * p.x + p.y * p.y).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_roundtrip() {
        let p = Point { x: 1.0, y: 2.0 };
        assert_eq!(serde_json::from_str::<Point>(&to_json(&p)).unwrap(), p);
    }

    #[tokio::test]
    async fn norm() {
        assert_eq!(delayed_norm(Point { x: 3.0, y: 4.0 }).await, 5.0);
    }
}
