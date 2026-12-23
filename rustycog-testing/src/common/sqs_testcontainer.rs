//! SQS `LocalStack` test container utilities
//!
//! This module provides a `LocalStack` SQS container for integration tests to verify real
//! event publishing functionality.

use aws_config::{BehaviorVersion, Region};
use aws_credential_types::Credentials;
use aws_sdk_sqs::{types::Message, Client, Config};
use rustycog::config::{load_config_part, QueueConfig, SqsConfig};
use rustycog::events::event::DomainEvent;
use serde_json::{json, Value};
use std::collections::HashMap;

mod terminal;
#[cfg(test)]
mod tests;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;
use testcontainers::{runners::AsyncRunner, GenericImage, ImageExt};
use tokio::sync::Mutex;
use tracing::{debug, info, warn};
use uuid;

/// Global test SQS container instance
static TEST_SQS_CONTAINER: OnceLock<Arc<Mutex<Option<Arc<TestSqsContainer>>>>> = OnceLock::new();

/// Test SQS container wrapper
pub struct TestSqsContainer {
    container: super::fixture_runtime::OwnedContainer,
    terminal: terminal::TerminalFixture,
    pub endpoint_url: String,
    pub port: u16,
}

impl TestSqsContainer {
    async fn check_liveness(&self) -> Result<super::fixture_runtime::ContainerObservation, String> {
        self.terminal
            .check(
                self.container.observe(),
                self.container.startup_log_categories(),
            )
            .await
    }

    /// Stop and remove the container
    pub async fn cleanup(self) {
        info!("Stopping and removing test SQS LocalStack container");
        if let Err(e) = self.container.stop().await {
            warn!("Failed to stop SQS container: {}", e);
        } else {
            info!("SQS container stopped successfully");
        }
        if let Err(e) = self.container.rm().await {
            warn!("Failed to remove SQS container: {}", e);
        } else {
            info!("SQS container removed successfully");
        }
        info!("Test SQS container cleanup completed");
    }
}

/// Test SQS fixture providing SQS connection and utilities
pub struct TestSqs {
    _container: Arc<TestSqsContainer>,
    pub client: Client,
    pub endpoint_url: String,
    pub queue_url: String,
    pub queue_urls: HashMap<String, String>,
    pub region: String,
}

impl TestSqs {
    /// Get or create the global test SQS instance
    ///
    /// # Errors
    ///
    /// Returns an error if the `LocalStack` container cannot be started, the SQS
    /// client cannot be created, `LocalStack` is not ready, or test queues cannot
    /// be created.
    pub async fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let (container, sqs_config) = get_or_create_test_sqs_container().await?;
        // A failed cached identity stays owned; never silently replace it.
        container.check_liveness().await?;
        let host = sqs_config.host.clone();
        let port = sqs_config.actual_port();
        let region = sqs_config.region.clone();

        // Parse the endpoint URL to get host and port
        let endpoint_url = container.endpoint_url.clone();

        let access_key_id = sqs_config
            .access_key_id
            .clone()
            .unwrap_or_else(|| "test".to_string());
        let secret_access_key = sqs_config
            .secret_access_key
            .clone()
            .unwrap_or_else(|| "test".to_string());
        let account_id = sqs_config.account_id.clone();

        // Set environment variables for SQS configuration so our app config picks it up.
        // SAFETY: Executed exclusively inside the testcontainer fixture bootstrap before
        // test service configuration is loaded; these `IAM_QUEUE__*` variables are written
        // once per singleton fixture initialization in test processes only.
        unsafe {
            // Configure queue type to SQS
            std::env::set_var("IAM_QUEUE__TYPE", "sqs");
            // Configure SQS-specific settings
            std::env::set_var("IAM_QUEUE__SQS__HOST", host);
            std::env::set_var("IAM_QUEUE__SQS__PORT", port.to_string());
            std::env::set_var("IAM_QUEUE__SQS__ENABLED", "true");
            std::env::set_var("IAM_QUEUE__SQS__REGION", &region);
            std::env::set_var("IAM_QUEUE__SQS__ACCESS_KEY_ID", access_key_id);
            std::env::set_var("IAM_QUEUE__SQS__SECRET_ACCESS_KEY", secret_access_key);
            std::env::set_var("IAM_QUEUE__SQS__ACCOUNT_ID", &account_id); // LocalStack default
        }

        // Create SQS client
        let client = Self::create_sqs_client(&endpoint_url, &region).await?;

        // The readiness error is a redacted diagnostic that can cross the
        // liveness await. Box the combined error only when returning it.
        if let Err(error) = Self::wait_for_localstack(&client).await {
            return match container.check_liveness().await {
                Ok(observed) => Err(format!("{error}; fixture={}", observed.diagnostic).into()),
                Err(terminal) => Err(format!("{error}; {terminal}").into()),
            };
        }

        // Create test queues using configured queue names
        let mut queue_urls = Self::create_test_queues(&client, &sqs_config).await?;
        let endpoint = super::fixture_runtime::endpoint()?;
        for url in queue_urls.values_mut() {
            *url = endpoint.rewrite_url(url, port)?;
        }
        let queue_url = Self::primary_queue_url(&sqs_config, &queue_urls)?;
        container.container.ready()?;

        Ok(Self {
            _container: container,
            client,
            endpoint_url,
            queue_url,
            queue_urls,
            region,
        })
    }

    /// Create SQS client configured for `LocalStack`
    async fn create_sqs_client(
        endpoint_url: &str,
        region: &str,
    ) -> Result<Client, Box<dyn std::error::Error>> {
        // Create credentials for LocalStack
        let credentials = Credentials::new("test", "test", None, None, "rustycog-test");

        // Configure AWS SDK for LocalStack
        let aws_config = aws_config::defaults(BehaviorVersion::latest())
            .region(Region::new(region.to_string()))
            .endpoint_url(endpoint_url)
            .credentials_provider(credentials)
            .load()
            .await;

        let sqs_config = Config::from(&aws_config);
        let client = Client::from_conf(sqs_config);

        Ok(client)
    }

    /// Require the SQS API, not just its TCP listener, before creating queues.
    async fn wait_for_localstack(client: &Client) -> Result<(), String> {
        Self::wait_for_sqs_ready(client, Duration::from_secs(30), Duration::from_millis(200)).await
    }

    async fn wait_for_sqs_ready(
        client: &Client,
        budget: Duration,
        interval: Duration,
    ) -> Result<(), String> {
        let started = tokio::time::Instant::now();
        let deadline = started + budget;
        let mut attempts = 0;
        let mut last_error = "no_completed_response".to_owned();
        let mut last_request_ms = 0;

        loop {
            if tokio::time::Instant::now() >= deadline {
                return Err(format!(
                    "LocalStack SQS ListQueues readiness deadline exceeded after {attempts} attempts; elapsed_ms={}; last_request_ms={last_request_ms}; request_pending=false; last_error={last_error}",
                    started.elapsed().as_millis()
                ));
            }
            attempts += 1;
            let request_started = tokio::time::Instant::now();
            match tokio::time::timeout_at(deadline, client.list_queues().max_results(1).send())
                .await
            {
                Ok(Ok(_)) => {
                    info!("LocalStack SQS API is ready after {} attempts", attempts);
                    return Ok(());
                }
                Ok(Err(error)) => {
                    last_request_ms = request_started.elapsed().as_millis();
                    // Categories only: SDK Display/source chains can include
                    // request URIs, provider messages or response bodies.
                    let category = match &error {
                        aws_sdk_sqs::error::SdkError::DispatchFailure(failure)
                            if failure.is_timeout() =>
                        {
                            "transport_timeout"
                        }
                        aws_sdk_sqs::error::SdkError::DispatchFailure(failure)
                            if failure.is_io() =>
                        {
                            "transport_io"
                        }
                        aws_sdk_sqs::error::SdkError::DispatchFailure(_) => "transport_other",
                        aws_sdk_sqs::error::SdkError::TimeoutError(_) => "sdk_timeout",
                        aws_sdk_sqs::error::SdkError::ResponseError(_) => "invalid_response",
                        aws_sdk_sqs::error::SdkError::ServiceError(_) => "service_error",
                        aws_sdk_sqs::error::SdkError::ConstructionFailure(_) => {
                            "request_construction"
                        }
                        _ => "unclassified",
                    };
                    last_error = category.to_owned();
                    if let Some(response) = error.raw_response() {
                        let status = response.status().as_u16();
                        last_error = format!("{category}:HTTP_{status}");
                        if status < 500 && status != 429 {
                            return Err(format!(
                                "LocalStack SQS ListQueues readiness rejected an invalid response (HTTP {status}); attempts={attempts}; last_request_ms={last_request_ms}; last_error={last_error}"
                            ));
                        }
                    }
                    debug!("LocalStack SQS API is not ready: {}", last_error);
                }
                Err(_) => {
                    return Err(format!(
                        "LocalStack SQS ListQueues readiness deadline exceeded after {attempts} attempts; elapsed_ms={}; last_request_ms={}; request_pending=true; last_error={last_error}",
                        started.elapsed().as_millis(), request_started.elapsed().as_millis()
                    ));
                }
            }
            tokio::time::sleep_until(deadline.min(tokio::time::Instant::now() + interval)).await;
        }
    }

    /// Create test queues using queue names from configuration
    async fn create_test_queues(
        client: &Client,
        sqs_config: &SqsConfig,
    ) -> Result<HashMap<String, String>, Box<dyn std::error::Error>> {
        let queue_names = sqs_config.all_queue_names();
        if queue_names.is_empty() {
            return Err("SQS test container requires at least one configured queue".into());
        }

        let mut queue_urls = HashMap::new();
        for queue_name in queue_names {
            debug!("Creating test queue with configured name: {}", queue_name);

            let result = client.create_queue().queue_name(&queue_name).send().await?;
            let queue_url = result.queue_url().unwrap_or_default().to_string();
            info!("Created test queue: {}", queue_url);

            queue_urls.insert(queue_name, queue_url);
        }

        Ok(queue_urls)
    }

    fn primary_queue_url(
        sqs_config: &SqsConfig,
        queue_urls: &HashMap<String, String>,
    ) -> Result<String, Box<dyn std::error::Error>> {
        if let Some(default_queue) = sqs_config.default_queues.first() {
            if let Some(queue_url) = queue_urls.get(default_queue) {
                return Ok(queue_url.clone());
            }
        }

        queue_urls
            .values()
            .next()
            .cloned()
            .ok_or_else(|| "SQS test container did not create any queues".into())
    }

    pub fn queue_url_for(&self, queue_name: &str) -> Option<&str> {
        self.queue_urls.get(queue_name).map(String::as_str)
    }

    /// Send a test message to the queue (raw string)
    ///
    /// # Errors
    ///
    /// Returns an error if the SQS send request fails.
    pub async fn send_message(
        &self,
        message_body: &str,
    ) -> Result<String, Box<dyn std::error::Error>> {
        self.send_message_to_queue_url(&self.queue_url, message_body)
            .await
    }

    /// Send a test message to a named queue (raw string)
    ///
    /// # Errors
    ///
    /// Returns an error if the named queue is unknown or the SQS send request fails.
    pub async fn send_message_to_queue(
        &self,
        queue_name: &str,
        message_body: &str,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let queue_url = self
            .queue_url_for(queue_name)
            .ok_or_else(|| format!("Queue '{queue_name}' not found in SQS fixture"))?;

        self.send_message_to_queue_url(queue_url, message_body)
            .await
    }

    async fn send_message_to_queue_url(
        &self,
        queue_url: &str,
        message_body: &str,
    ) -> Result<String, Box<dyn std::error::Error>> {
        debug!("Sending message to queue: {}", queue_url);

        let result = self
            .client
            .send_message()
            .queue_url(queue_url)
            .message_body(message_body)
            .send()
            .await?;

        let message_id = result.message_id().unwrap_or("unknown").to_string();
        debug!("Message sent with ID: {}", message_id);

        Ok(message_id)
    }

    /// Send a domain event to the queue (formatted like the SQS publisher)
    ///
    /// # Errors
    ///
    /// Returns an error if the event cannot be serialized or the SQS send request fails.
    pub async fn send_event(
        &self,
        event: &dyn DomainEvent,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let message_body = Self::serialize_event(event)?;
        self.send_message(&message_body).await
    }

    /// Send a domain event to a named queue (formatted like the SQS publisher)
    ///
    /// # Errors
    ///
    /// Returns an error if the event cannot be serialized, the named queue is
    /// unknown, or the SQS send request fails.
    pub async fn send_event_to_queue(
        &self,
        queue_name: &str,
        event: &dyn DomainEvent,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let message_body = Self::serialize_event(event)?;
        self.send_message_to_queue(queue_name, &message_body).await
    }

    /// Serialize domain event to SQS message body (same as SQS publisher)
    fn serialize_event(event: &dyn DomainEvent) -> Result<String, Box<dyn std::error::Error>> {
        // Get the event JSON and parse it back to a Value so it's properly structured in the data field
        let event_json_str = event
            .to_json()
            .map_err(|e| format!("Failed to get event JSON: {e}"))?;
        let event_data: serde_json::Value = serde_json::from_str(&event_json_str)
            .map_err(|e| format!("Failed to parse event JSON: {e}"))?;

        let message_body = json!({
            "event_id": event.event_id(),
            "event_type": event.event_type(),
            "aggregate_id": event.aggregate_id(),
            "occurred_at": event.occurred_at(),
            "version": event.version(),
            "data": event_data,
            "metadata": event.metadata()
        });

        serde_json::to_string(&message_body)
            .map_err(|e| format!("Failed to serialize event for SQS: {e}").into())
    }

    /// Receive messages from the queue
    ///
    /// # Errors
    ///
    /// Returns an error if the SQS receive request fails.
    pub async fn receive_messages(
        &self,
        max_messages: i32,
        wait_time_seconds: i32,
    ) -> Result<Vec<Message>, Box<dyn std::error::Error>> {
        self.receive_messages_from_queue_url(&self.queue_url, max_messages, wait_time_seconds)
            .await
    }

    /// Receive messages from a named queue
    ///
    /// # Errors
    ///
    /// Returns an error if the named queue is unknown or the SQS receive request fails.
    pub async fn receive_messages_from_queue(
        &self,
        queue_name: &str,
        max_messages: i32,
        wait_time_seconds: i32,
    ) -> Result<Vec<Message>, Box<dyn std::error::Error>> {
        let queue_url = self
            .queue_url_for(queue_name)
            .ok_or_else(|| format!("Queue '{queue_name}' not found in SQS fixture"))?;

        self.receive_messages_from_queue_url(queue_url, max_messages, wait_time_seconds)
            .await
    }

    async fn receive_messages_from_queue_url(
        &self,
        queue_url: &str,
        max_messages: i32,
        wait_time_seconds: i32,
    ) -> Result<Vec<Message>, Box<dyn std::error::Error>> {
        debug!("Receiving messages from queue: {}", queue_url);

        let result = self
            .client
            .receive_message()
            .queue_url(queue_url)
            .max_number_of_messages(max_messages)
            .wait_time_seconds(wait_time_seconds)
            .send()
            .await?;

        let messages = result.messages().to_vec();
        debug!("Received {} messages", messages.len());

        Ok(messages)
    }

    /// Delete a message from the queue
    ///
    /// # Errors
    ///
    /// Returns an error if the SQS delete request fails.
    pub async fn delete_message(
        &self,
        receipt_handle: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.delete_message_from_queue_url(&self.queue_url, receipt_handle)
            .await
    }

    async fn delete_message_from_queue_url(
        &self,
        queue_url: &str,
        receipt_handle: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        debug!("Deleting message from queue: {}", queue_url);

        self.client
            .delete_message()
            .queue_url(queue_url)
            .receipt_handle(receipt_handle)
            .send()
            .await?;

        debug!("Message deleted successfully");
        Ok(())
    }

    /// Get all messages from the queue (non-destructive polling)
    ///
    /// # Errors
    ///
    /// Returns an error if polling the queue fails.
    pub async fn get_all_messages(
        &self,
        max_wait_secs: u64,
    ) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        self.get_all_messages_from_queue_url(&self.queue_url, max_wait_secs)
            .await
    }

    /// Get all messages from a named queue (non-destructive polling)
    ///
    /// # Errors
    ///
    /// Returns an error if the named queue is unknown or polling the queue fails.
    pub async fn get_all_messages_from_queue(
        &self,
        queue_name: &str,
        max_wait_secs: u64,
    ) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        let queue_url = self
            .queue_url_for(queue_name)
            .ok_or_else(|| format!("Queue '{queue_name}' not found in SQS fixture"))?;

        self.get_all_messages_from_queue_url(queue_url, max_wait_secs)
            .await
    }

    async fn get_all_messages_from_queue_url(
        &self,
        queue_url: &str,
        max_wait_secs: u64,
    ) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        debug!(
            "Getting all messages from queue with max wait: {} seconds",
            max_wait_secs
        );

        let mut all_messages = Vec::new();
        let start_time = std::time::Instant::now();

        while start_time.elapsed().as_secs() < max_wait_secs {
            let messages = self
                .receive_messages_from_queue_url(queue_url, 10, 1)
                .await?;

            if messages.is_empty() {
                // No messages, wait a bit before trying again
                tokio::time::sleep(Duration::from_millis(500)).await;
                continue;
            }

            for message in messages {
                if let Some(body) = message.body() {
                    all_messages.push(body.to_string());
                }

                // Delete the message to avoid reprocessing
                if let Some(receipt_handle) = message.receipt_handle() {
                    if let Err(e) = self
                        .delete_message_from_queue_url(queue_url, receipt_handle)
                        .await
                    {
                        warn!("Failed to delete message: {}", e);
                    }
                }
            }
        }

        debug!("Retrieved {} messages total", all_messages.len());
        Ok(all_messages)
    }

    /// Wait for a specific number of messages to be available
    ///
    /// # Errors
    ///
    /// Returns an error if polling the queue fails or the expected number of
    /// messages is not received within `max_wait_secs`.
    pub async fn wait_for_messages(
        &self,
        expected_count: usize,
        max_wait_secs: u64,
    ) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        self.wait_for_messages_from_queue_url(&self.queue_url, expected_count, max_wait_secs)
            .await
    }

    /// Wait for a specific number of messages to be available on a named queue
    ///
    /// # Errors
    ///
    /// Returns an error if the named queue is unknown, polling fails, or the
    /// expected number of messages is not received within `max_wait_secs`.
    pub async fn wait_for_messages_from_queue(
        &self,
        queue_name: &str,
        expected_count: usize,
        max_wait_secs: u64,
    ) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        let queue_url = self
            .queue_url_for(queue_name)
            .ok_or_else(|| format!("Queue '{queue_name}' not found in SQS fixture"))?;

        self.wait_for_messages_from_queue_url(queue_url, expected_count, max_wait_secs)
            .await
    }

    async fn wait_for_messages_from_queue_url(
        &self,
        queue_url: &str,
        expected_count: usize,
        max_wait_secs: u64,
    ) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        debug!(
            "Waiting for {} messages with max wait: {} seconds",
            expected_count, max_wait_secs
        );

        let mut all_messages = Vec::new();
        let start_time = std::time::Instant::now();

        while all_messages.len() < expected_count && start_time.elapsed().as_secs() < max_wait_secs
        {
            let messages = self
                .receive_messages_from_queue_url(queue_url, 10, 2)
                .await?;

            self.collect_received_messages(queue_url, messages, expected_count, &mut all_messages)
                .await;

            if all_messages.len() < expected_count {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }

        if all_messages.len() < expected_count {
            return Err(format!(
                "Only received {} out of {} expected messages within {} seconds",
                all_messages.len(),
                expected_count,
                max_wait_secs
            )
            .into());
        }

        debug!("Successfully received {} messages", all_messages.len());
        Ok(all_messages)
    }

    async fn collect_received_messages(
        &self,
        queue_url: &str,
        messages: Vec<Message>,
        expected_count: usize,
        all_messages: &mut Vec<String>,
    ) {
        for message in messages {
            if let Some(body) = message.body() {
                all_messages.push(body.to_string());
            }

            if let Some(receipt_handle) = message.receipt_handle() {
                self.delete_received_message(queue_url, receipt_handle)
                    .await;
            }

            if all_messages.len() >= expected_count {
                break;
            }
        }
    }

    async fn delete_received_message(&self, queue_url: &str, receipt_handle: &str) {
        if let Err(e) = self
            .delete_message_from_queue_url(queue_url, receipt_handle)
            .await
        {
            warn!("Failed to delete message: {}", e);
        }
    }

    /// Purge all messages from the queue
    ///
    /// # Errors
    ///
    /// Returns an error if the SQS purge request fails.
    pub async fn purge_queue(&self) -> Result<(), Box<dyn std::error::Error>> {
        self.purge_queue_url(&self.queue_url).await
    }

    /// Purge all messages from a named queue
    ///
    /// # Errors
    ///
    /// Returns an error if the named queue is unknown or the SQS purge request fails.
    pub async fn purge_queue_named(
        &self,
        queue_name: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let queue_url = self
            .queue_url_for(queue_name)
            .ok_or_else(|| format!("Queue '{queue_name}' not found in SQS fixture"))?;

        self.purge_queue_url(queue_url).await
    }

    async fn purge_queue_url(&self, queue_url: &str) -> Result<(), Box<dyn std::error::Error>> {
        debug!("Purging queue: {}", queue_url);

        self.client
            .purge_queue()
            .queue_url(queue_url)
            .send()
            .await?;

        info!("Queue purged successfully");
        Ok(())
    }
}

fn require_test_sqs_config() -> Result<SqsConfig, Box<dyn std::error::Error>> {
    match load_config_part::<QueueConfig>("queue")? {
        QueueConfig::Sqs(sqs_config) => Ok(sqs_config),
        QueueConfig::Kafka(_) => Err(
            "Configuration is set to Kafka, but SQS test container requires SQS configuration. Environment variables may not be set correctly.".into(),
        ),
        QueueConfig::Disabled => Err(
            "Queue is disabled, but SQS test container requires SQS configuration. Environment variables may not be set correctly.".into(),
        ),
    }
}

fn sqs_config_for_container(
    container: &TestSqsContainer,
) -> Result<SqsConfig, Box<dyn std::error::Error>> {
    let mut sqs_config = require_test_sqs_config()?;
    sqs_config.host = super::fixture_runtime::endpoint()?.host;
    sqs_config.port = container.port;
    sqs_config.endpoint_url = Some(container.endpoint_url.clone());
    Ok(sqs_config)
}

const LOCALSTACK_ENV: &[(&str, &str)] = &[
    ("SERVICES", "sqs"),
    ("DEBUG", "1"),
    ("SKIP_SSL_CERT_DOWNLOAD", "1"),
    ("SKIP_INFRA_DOWNLOADS", "1"),
    ("DISABLE_EVENTS", "1"),
    ("EAGER_SERVICE_LOADING", "1"),
    ("DATA_DIR", "/tmp/localstack/data"),
    ("DOCKER_HOST", "unix:///var/run/docker.sock"),
    ("HOST_TMP_FOLDER", "/tmp"),
];

fn build_localstack_image(
    container_name: &str,
    sqs_port: u16,
) -> testcontainers::ContainerRequest<GenericImage> {
    let mut request: testcontainers::ContainerRequest<GenericImage> =
        GenericImage::new("localstack/localstack", "3.0.2").into();
    for (key, value) in LOCALSTACK_ENV {
        request = request.with_env_var(*key, *value);
    }
    request
        .with_container_name(container_name)
        .with_mapped_port(sqs_port, testcontainers::core::ContainerPort::Tcp(4566))
}

async fn start_test_sqs_container(
) -> Result<(Arc<TestSqsContainer>, SqsConfig), Box<dyn std::error::Error>> {
    info!("Creating new SQS LocalStack test container");

    // Use only the explicitly classified runner endpoint.
    let endpoint = super::fixture_runtime::endpoint()?;

    // Clear only the SQS port cache to ensure fresh random port generation
    SqsConfig::clear_port_cache();

    let mut sqs_config = require_test_sqs_config()?;
    let sqs_port = sqs_config.actual_port();

    let attempt = super::fixture_runtime::Attempt::prepare("sqs", sqs_port).await?;
    let localstack_image = build_localstack_image(attempt.name(), sqs_port);

    info!("Starting LocalStack SQS container on port {}...", sqs_port);
    let sqs_container = attempt.start(localstack_image.start()).await?;
    let sqs_port = sqs_container
        .mapped_port(testcontainers::core::ContainerPort::Tcp(4566))
        .await?;

    let endpoint_url = endpoint.http(sqs_port)?;
    sqs_config.host = endpoint.host.clone();
    sqs_config.port = sqs_port;
    sqs_config.endpoint_url = Some(endpoint_url.clone());

    info!("Test SQS LocalStack container started");
    info!("Endpoint URL: {}", endpoint_url);

    Ok((
        Arc::new(TestSqsContainer {
            container: sqs_container,
            terminal: terminal::TerminalFixture::default(),
            endpoint_url,
            port: sqs_port,
        }),
        sqs_config,
    ))
}

/// Get or create the global test SQS container.
/// Holds the singleton mutex across start so a second LocalStack is not launched.
async fn get_or_create_test_sqs_container(
) -> Result<(Arc<TestSqsContainer>, SqsConfig), Box<dyn std::error::Error>> {
    let container_mutex = TEST_SQS_CONTAINER.get_or_init(|| Arc::new(Mutex::new(None)));
    let mut container_guard = container_mutex.lock().await;

    if let Some(container) = container_guard.as_ref().cloned() {
        drop(container_guard);
        let sqs_config = sqs_config_for_container(&container)?;
        return Ok((container, sqs_config));
    }

    let (test_container, sqs_config) = start_test_sqs_container().await?;
    *container_guard = Some(test_container.clone());
    drop(container_guard);
    Ok((test_container, sqs_config))
}

/// Test fixture for SQS integration tests
pub struct TestSqsFixture {
    pub sqs: TestSqs,
}

impl TestSqsFixture {
    /// Create a new SQS test fixture
    ///
    /// # Errors
    ///
    /// Returns an error if the shared SQS test instance cannot be created.
    pub async fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let sqs = TestSqs::new().await?;
        Ok(Self { sqs })
    }

    /// Wait for and verify a specific event was published
    ///
    /// # Errors
    ///
    /// Returns an error if messages cannot be read or no event of the given type
    /// appears within `timeout_secs`.
    pub async fn verify_event_published(
        &self,
        event_type: &str,
        timeout_secs: u64,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
        let messages = self.sqs.get_all_messages(timeout_secs).await?;

        for message in messages {
            if let Ok(event) = serde_json::from_str::<serde_json::Value>(&message) {
                if let Some(event_type_value) = event.get("event_type") {
                    if event_type_value == event_type {
                        return Ok(event);
                    }
                }
            }
        }

        Err(
            format!("Event with type '{event_type}' not found within {timeout_secs} seconds")
                .into(),
        )
    }

    /// Send a test event to the queue
    ///
    /// # Errors
    ///
    /// Returns an error if the event cannot be serialized or the SQS send request fails.
    pub async fn send_test_event(
        &self,
        event_type: &str,
        aggregate_id: &str,
        data: Value,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let event = serde_json::json!({
            "event_id": uuid::Uuid::new_v4().to_string(),
            "event_type": event_type,
            "aggregate_id": aggregate_id,
            "occurred_at": chrono::Utc::now().to_rfc3339(),
            "version": 1,
            "data": data,
            "metadata": {}
        });

        self.sqs.send_message(&serde_json::to_string(&event)?).await
    }

    /// Cleanup SQS container (for test cleanup)
    ///
    /// # Errors
    ///
    /// Returns an error for active consumers, unresolved creation identity, or
    /// unverified teardown. Foreign resources are never adopted or removed.
    pub async fn cleanup_container() -> Result<(), Box<dyn std::error::Error>> {
        // Still release known owned handles if another creation is UNKNOWN.
        let _ = super::fixture_runtime::join_fixture_creations().await;
        let container_mutex = TEST_SQS_CONTAINER.get();
        if let Some(container_mutex) = container_mutex {
            let mut container_guard = container_mutex.lock().await;
            if container_guard.is_some() {
                info!("Manually cleaning up test SQS container");

                match super::fixture_runtime::take_unshared(&mut container_guard) {
                    Ok(None) => {}
                    Ok(Some(container)) => {
                        container.cleanup().await;
                    }
                    Err(arc) => {
                        arc.container.deferred();
                        return Err("SQS cleanup deferred: active consumers".into());
                    }
                }
            }
        }
        super::fixture_runtime::join_fixture_creations().await?;
        Ok(())
    }
}
