use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use async_channel::Sender;
use smol::Task;
use smol::lock::Mutex;
use smol_timeout::TimeoutExt;

use crate::app::AppId;
use crate::namespace::{
    NamespaceUrn,
    connection::*,
    heartbeat::*,
    receiver::{self, *},
};
use crate::{App, Response, Volume};

use super::{Client, Error, Payload};

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Debug)]
struct Session {
    client: Client,
    connections: HashMap<String, (Sender<()>, async_channel::Receiver<()>)>,
    _task: Task<()>,
}

#[derive(Debug, Clone)]
pub struct Receiver {
    session: Arc<Mutex<Option<Session>>>,
    platform: App,

    // Ids for request messages which get incremented
    request_id: Arc<Mutex<u32>>,
    requests: Arc<Mutex<HashMap<u32, Sender<Response>>>>,
    receivers: Arc<Mutex<Vec<Sender<Response>>>>,
}

impl Receiver {
    pub fn new() -> Self {
        Self {
            session: Arc::default(),
            platform: App::receiver(),
            request_id: Arc::default(),
            requests: Arc::default(),
            receivers: Arc::default(),
        }
    }

    pub async fn connect(&self, addr: IpAddr) -> Result<(), Error> {
        self.connect_with_socket_addr(SocketAddr::new(addr, 8009))
            .await
    }

    pub async fn connect_with_socket_addr(&self, addr: SocketAddr) -> Result<(), Error> {
        let client = Client::connect_with_socket_addr(addr).await?;
        let receiver_id = &self.platform.transport_id;

        // Establish virtual connection with cast receiver
        client
            .send(receiver_id.clone(), Connection::Connect, None)
            .await?;

        // Ensure we're successfully connected by doing a ping <-> pong sequence
        client
            .send(receiver_id.clone(), Heartbeat::Ping, None)
            .await?;
        client.receive().await?;

        let mut session = self.session.lock().await;
        *session = Some(Session {
            client: client.clone(),
            connections: HashMap::from([(receiver_id.clone(), async_channel::bounded(1))]),
            _task: smol::spawn(self.clone().receive_messages(client)),
        });

        Ok(())
    }

    /// Only closes the underlying connection, does not stop any running applications.
    pub async fn disconnect(&self) {
        // Try to close the virtual connection, but don't care about the result
        let _ = self.send(&self.platform, Connection::Close).await;

        *self.session.lock().await = None;

        // Reset requestId counter
        *self.request_id.lock().await = 0;
    }

    pub async fn is_connected(&self) -> bool {
        self.client().await.is_some()
    }

    /// Waits until the current connection is closed
    pub async fn connection_closed(&self) {
        self.app_closed(&self.platform).await;
    }

    /// Waits until an app launched with [`Receiver::launch_app`] is closed
    pub async fn app_closed(&self, app: &App) {
        let closed = self
            .session
            .lock()
            .await
            .as_ref()
            .and_then(|s| s.connections.get(&app.transport_id))
            .map(|(_, closed)| closed.clone());

        if let Some(closed) = closed {
            let _ = closed.recv().await;
        }
    }

    pub async fn local_addr(&self) -> Result<SocketAddr, Error> {
        let client = self.client().await.ok_or(Error::NoConnection)?;
        Ok(client.local_addr())
    }

    /// Currently running applications
    pub async fn applications(&self) -> Result<Vec<App>, Error> {
        Ok(self.status().await?.applications.unwrap_or_default())
    }

    pub async fn launch_app(&self, app_id: AppId) -> Result<App, Error> {
        let response = self
            .send_request(
                &self.platform,
                receiver::Receiver::launch_request(app_id.clone()),
            )
            .await?;

        if let Payload::Receiver(payload) = response.payload {
            if let receiver::Receiver::LaunchError(LaunchErrorResponse { reason }) = payload {
                return Err(Error::LaunchError(reason));
            }

            if let receiver::Receiver::ReceiverStatus(ReceiverStatusResponse { status }) = payload
                && let Some(apps) = status.applications
            {
                for app in apps {
                    if app.app_id == app_id {
                        if let Some(session) = self.session.lock().await.as_mut() {
                            session
                                .connections
                                .entry(app.transport_id.clone())
                                .or_insert_with(|| async_channel::bounded(1));
                        }

                        // Establish new virtual connection to be able to send/receive app specific payloads
                        self.send(&app, Connection::Connect).await?;
                        return Ok(app);
                    }
                }
            }
        }

        Err(Error::NoResponse)
    }

    pub async fn stop_app(&self, app: &App) -> Result<(), Error> {
        self.send_request(
            &self.platform,
            receiver::Receiver::stop_request(app.session_id.clone()),
        )
        .await?;
        Ok(())
    }

    pub async fn volume(&self) -> Result<Volume, Error> {
        Ok(self.status().await?.volume)
    }

    pub async fn set_volume(&self, level: f64, muted: bool) -> Result<(), Error> {
        self.send_request(
            &self.platform,
            receiver::Receiver::set_volume_request(level, muted),
        )
        .await?;
        Ok(())
    }

    pub async fn status(&self) -> Result<Status, Error> {
        let response = self
            .send_request(&self.platform, receiver::Receiver::GetStatus)
            .await?;

        if let Payload::Receiver(receiver::Receiver::ReceiverStatus(ReceiverStatusResponse {
            status,
        })) = response.payload
        {
            return Ok(status);
        }

        Err(Error::NoResponse)
    }

    pub async fn send<P: Into<Payload>>(&self, app: &App, payload: P) -> Result<(), Error> {
        let payload: Payload = payload.into();
        let namespace = payload.namespace();
        if !app.namespaces.contains(&namespace) && namespace != NamespaceUrn::Connection {
            debug!(
                "Unsupported namespace {}, app supports: {:#?}",
                namespace, app.namespaces
            );
            return Err(Error::UnsupportedNamespace);
        }

        let client = match self.client().await {
            Some(client) => client,
            None => {
                return Err(Error::NoConnection);
            }
        };

        client.send(app.transport_id.clone(), payload, None).await?;
        Ok(())
    }

    pub async fn send_request<P: Into<Payload>>(
        &self,
        app: &App,
        payload: P,
    ) -> Result<Response, Error> {
        let payload: Payload = payload.into();
        let namespace = payload.namespace();
        if !app.namespaces.contains(&namespace) && namespace != NamespaceUrn::Connection {
            dbg!(&payload);
            debug!(
                "Unsupported namespace {}, app supports: {:#?}",
                namespace, app.namespaces
            );
            return Err(Error::UnsupportedNamespace);
        }

        let client = match self.client().await {
            Some(client) => client,
            None => {
                return Err(Error::NoConnection);
            }
        };

        let (response_tx, response_rx) = async_channel::bounded(1);

        // Each request message gets a unique requestId
        let request_id = {
            let mut id = self.request_id.lock().await;
            *id += 1;
            *id
        };

        // Store request to be able to assign the response in `process_message()`
        let mut requests = self.requests.lock().await;
        requests.insert(request_id, response_tx);
        drop(requests);

        client
            .send(app.transport_id.clone(), payload, Some(request_id))
            .await?;

        // Wait up to 10 seconds before giving up the request
        let res = response_rx.recv().timeout(Duration::from_secs(10)).await;
        match res {
            Some(response) => Ok(response?),
            None => {
                let mut requests = self.requests.lock().await;
                requests.remove(&request_id);
                Err(Error::ResponseTimeout)
            }
        }
    }

    pub async fn receive(&self) -> Result<Response, Error> {
        let (response_tx, response_rx) = async_channel::bounded(1);
        let mut receivers = self.receivers.lock().await;
        receivers.push(response_tx);
        drop(receivers);

        response_rx.recv().await.map_err(|_| Error::NoResponse)
    }

    async fn receive_messages(self, client: Client) {
        loop {
            match self.receive_or_ping(&client).await {
                Ok(response) => {
                    if let Err(err) = self.process_response(response).await {
                        warn!("Unable to process received message: {}", err)
                    }
                }
                Err(err) => {
                    error!("Unable to receive message: {}", err);
                    break;
                }
            }
        }

        let mut session = self.session.lock().await;
        if session
            .as_ref()
            .is_some_and(|s| s.client.local_addr() == client.local_addr())
        {
            *session = None;
        }
    }

    async fn receive_or_ping(&self, client: &Client) -> Result<Response, Error> {
        let mut response = pin!(client.receive());
        if let Some(response) = response.as_mut().timeout(HEARTBEAT_INTERVAL).await {
            return response;
        }

        client
            .send(self.platform.transport_id.clone(), Heartbeat::Ping, None)
            .await?;
        response
            .timeout(HEARTBEAT_INTERVAL)
            .await
            .unwrap_or(Err(Error::ResponseTimeout))
    }

    async fn process_response(&self, response: Response) -> Result<(), Error> {
        // Check if this payload is a response to a sent request
        if let Some(request_id) = response.request_id
            && request_id != 0
        {
            match self.requests.lock().await.remove(&request_id) {
                Some(sender) => sender.send(response.clone()).await.map_err(Box::new)?,
                None => debug!("Ignore payload with unknown requestId"),
            }
        }

        if let Payload::Heartbeat(Heartbeat::Ping) = &response.payload {
            self.send(&self.platform, Heartbeat::Pong).await?;
        }

        if let Payload::Connection(Connection::Close) = &response.payload
            && let Some(session) = self.session.lock().await.as_mut()
        {
            session.connections.remove(&response.source_id);
        }

        let mut receivers = self.receivers.lock().await;
        for receiver in receivers.split_off(0) {
            let _ = receiver.send(response.clone()).await;
        }

        Ok(())
    }

    async fn client(&self) -> Option<Client> {
        self.session.lock().await.as_ref().map(|s| s.client.clone())
    }
}

impl Default for Receiver {
    fn default() -> Self {
        Self::new()
    }
}
