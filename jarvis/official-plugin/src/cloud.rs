use crate::{Callback, Result};
use jarvis_cloud::{LiveSocket, Provider};
use serde_json::{Value, json};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

pub struct Cloud {
    provider: Provider,
    services: Callback,
    current: Mutex<Option<Arc<LiveSocket>>>,
    next: AtomicU64,
}

impl Cloud {
    pub fn new(id: &str, services: Callback) -> std::result::Result<Self, String> {
        Ok(Self {
            provider: Provider::new(id)?,
            services,
            current: Mutex::new(None),
            next: AtomicU64::new(1),
        })
    }

    pub async fn request(&self, method: &str, mut params: Value) -> Result {
        if method == self.provider.id() {
            let network = (self.services)("network".into(), Value::Null).await?;
            return self.provider.request(params, network).await;
        }
        if method == "live.open" {
            let key = params["key"].as_str().ok_or("Нет API-ключа")?;
            let network = (self.services)("network".into(), Value::Null).await?;
            let session = params.get("session").filter(|value| !value.is_null());
            let socket = self.provider.socket_for(key, &network, session).await?;
            let id = self.next.fetch_add(1, Ordering::Relaxed);
            let live = Arc::new(LiveSocket::new(id, socket));
            if let Some(previous) = self.current.lock().unwrap().replace(live) {
                previous.stop();
            }
            return Ok(json!({"id":id}));
        }
        let id = params["id"].as_u64().ok_or("Нет голосовой сессии")?;
        if method == "live.close" {
            let mut current = self.current.lock().unwrap();
            if current.as_ref().is_some_and(|live| live.id == id) {
                if let Some(live) = current.take() {
                    live.stop();
                }
            }
            return Ok(Value::Null);
        }
        let live = self
            .current
            .lock()
            .unwrap()
            .clone()
            .filter(|live| live.id == id)
            .ok_or("Голосовая сессия завершилась")?;
        match method {
            "live.send" => live.send(params["event"].take()).await,
            "live.recv" => live.recv().await,
            _ => Err(format!("Неподдерживаемый метод {method}")),
        }
    }

    pub fn stop(&self) {
        if let Some(live) = self.current.lock().unwrap().take() {
            live.stop();
        }
        self.provider.close();
    }
}
