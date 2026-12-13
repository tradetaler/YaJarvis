//! Общий транспорт голосовых сессий ядра и плагина.
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{Mutex, mpsc, oneshot},
    task::AbortHandle,
    time::timeout,
};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};

type Event = Result<Value, String>;
type Delivery = oneshot::Sender<Result<(), String>>;
const DISCONNECTED: &str = "Обрыв голосового соединения";

pub struct LiveSocket {
    pub id: u64,
    outgoing: mpsc::Sender<(Value, Delivery)>,
    incoming: Mutex<mpsc::Receiver<Event>>,
    task: AbortHandle,
}

impl Drop for LiveSocket {
    fn drop(&mut self) {
        self.stop();
    }
}

impl LiveSocket {
    pub fn new<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
        id: u64,
        socket: WebSocketStream<S>,
    ) -> Self {
        let (mut writer, mut reader) = socket.split();
        let (outgoing, mut writes) = mpsc::channel::<(Value, Delivery)>(8);
        let (events, incoming) = mpsc::channel(12);
        let task = tokio::spawn(async move {
            // Медленное чтение ответа не должно останавливать отправку микрофона.
            let send = async {
                while let Some((value, ack)) = writes.recv().await {
                    if ack.is_closed() {
                        continue;
                    }
                    let result = match timeout(
                        Duration::from_secs(4),
                        writer.send(value.to_string().into()),
                    )
                    .await
                    {
                        Ok(Ok(())) => Ok(()),
                        Ok(Err(_)) => Err(DISCONNECTED.to_string()),
                        Err(_) => Err("Истекло время отправки голоса".to_string()),
                    };
                    let failed = result.is_err();
                    let _ = ack.send(result);
                    if failed {
                        break;
                    }
                }
            };
            let receive = async {
                loop {
                    let event = match reader.next().await {
                        Some(Ok(Message::Close(frame))) => {
                            let (code, reason) = frame
                                .map(|f| (u16::from(f.code), f.reason.to_string()))
                                .unwrap_or((1000, String::new()));
                            let _ = events.send(Ok(json!({"close":reason,"code":code}))).await;
                            break;
                        }
                        Some(Ok(message)) if message.is_text() || message.is_binary() => {
                            serde_json::from_slice::<Value>(&message.into_data())
                                .map(|event| json!({"event":event}))
                                .map_err(|_| "Неверное голосовое событие".to_string())
                        }
                        Some(Ok(_)) => continue,
                        Some(Err(_)) | None => Err(DISCONNECTED.to_string()),
                    };
                    let failed = event.is_err();
                    if events.send(event).await.is_err() || failed {
                        break;
                    }
                }
            };
            tokio::select! { _ = receive => {}, _ = send => {} }
        })
        .abort_handle();
        Self {
            id,
            outgoing,
            incoming: Mutex::new(incoming),
            task,
        }
    }

    pub async fn send(&self, value: Value) -> Event {
        let (ack, result) = oneshot::channel();
        self.outgoing
            .send((value, ack))
            .await
            .map_err(|_| DISCONNECTED)?;
        result.await.map_err(|_| DISCONNECTED)??;
        Ok(Value::Null)
    }

    pub async fn recv(&self) -> Event {
        let mut incoming = self.incoming.lock().await;
        match timeout(Duration::from_secs(12), incoming.recv()).await {
            Ok(value) => value.unwrap_or(Ok(Value::Null)),
            Err(_) => Ok(json!({"idle": true})),
        }
    }

    pub fn stop(&self) {
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::tungstenite::protocol::Role;

    #[tokio::test]
    async fn microphone_flows_even_when_response_queue_is_full() {
        let (a, b) = tokio::io::duplex(16384);
        let live = LiveSocket::new(
            1,
            WebSocketStream::from_raw_socket(a, Role::Client, None).await,
        );
        let mut server = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
        for i in 0..16 {
            server
                .send(json!({"index":i}).to_string().into())
                .await
                .unwrap();
        }
        tokio::task::yield_now().await;
        let audio = json!({"type":"input_audio_buffer.append","audio":"AQI="});
        timeout(Duration::from_secs(1), live.send(audio.clone()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            server.next().await.unwrap().unwrap().into_text().unwrap(),
            audio.to_string()
        );
        for i in 0..16 {
            assert_eq!(live.recv().await.unwrap()["event"]["index"], i);
        }
        drop(server);
        assert!(live.recv().await.is_err());
        assert!(live.send(audio).await.is_err());
    }

    #[tokio::test]
    async fn broken_writer_never_confirms_delivery() {
        let (a, b) = tokio::io::duplex(64);
        let live = LiveSocket::new(
            1,
            WebSocketStream::from_raw_socket(a, Role::Client, None).await,
        );
        drop(b);
        assert!(live.send(json!({"type":"session.update"})).await.is_err());
    }
}
