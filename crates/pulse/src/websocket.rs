//! /ws — cada cliente se suscribe al broadcast de `AppState::ws_tx` y recibe
//! una copia de cada evento que llega de VORTEX por ZeroMQ (ver `zmq_receiver`).

use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::IntoResponse;
use tokio::sync::broadcast;

use crate::state::AppState;

pub async fn ws_handler(ws: WebSocketUpgrade, State(state): State<AppState>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

async fn handle_socket(mut socket: WebSocket, state: AppState) {
    let mut rx = state.ws_tx.subscribe();

    loop {
        tokio::select! {
            evento = rx.recv() => {
                match evento {
                    Ok(mensaje) => {
                        if socket.send(Message::Text(mensaje)).await.is_err() {
                            // El cliente se desconecto (o el socket fallo):
                            // no hay nada mas que hacer con esta conexion.
                            break;
                        }
                    }
                    // Este cliente se quedo atras y perdio mensajes viejos:
                    // seguimos con los nuevos, no tiene sentido reintentar
                    // eventos que ya no son el estado actual.
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            entrante = socket.recv() => {
                match entrante {
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(_)) => {
                        // No esperamos comandos del cliente por este canal;
                        // se ignora cualquier mensaje entrante.
                    }
                    Some(Err(_)) => break,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn broadcast_sender_delivers_to_a_subscriber() {
        let (tx, mut rx) = broadcast::channel::<String>(16);

        tx.send("{\"type\":\"alert\"}".to_string())
            .expect("hay al menos un suscriptor");

        let recibido = rx.recv().await.expect("mensaje disponible");
        assert_eq!(recibido, "{\"type\":\"alert\"}");
    }
}
