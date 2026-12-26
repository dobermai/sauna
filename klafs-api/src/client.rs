use std::sync::Arc;

use reqwest::cookie::{CookieStore, Jar};
use reqwest::{Client, RequestBuilder, Url};
use scraper::{Html, Selector};
use serde::Serialize;
use tracing::{debug, info, instrument};

use crate::debug::{DebugConfig, HttpDebugger, Timer};
use crate::error::{KlafsError, Result};
use crate::models::{
    LightChangeRequest, LightType, PowerControlRequest, SaunaInfo, SaunaMode, SaunaSettings,
    SaunaStatus, SetHumidityRequest, SetModeRequest, SetSelectedTimeRequest, SetTemperatureRequest,
    StopCabinRequest,
};
use crate::response::{Response, is_account_locked};

// ─────────────────────────────────────────────────────────────────────────────
// Validation Helpers
// ─────────────────────────────────────────────────────────────────────────────

macro_rules! validate_range {
    ($value:expr, $min:expr, $max:expr, $name:expr) => {
        if !($min..=$max).contains(&$value) {
            return Err(KlafsError::InvalidParameter {
                message: format!(
                    "{} must be between {} and {}, got {}",
                    $name, $min, $max, $value
                ),
            });
        }
    };
}

/// Default base URL for the Klafs API
pub const DEFAULT_BASE_URL: &str = "https://sauna-app-19.klafs.com";

/// User agent to use for requests (mimics the mobile app)
const USER_AGENT: &str = "KlafsSaunaApp/1.0";
const AUTH_COOKIE_NAME: &str = ".ASPXAUTH";

/// Configuration for the Klafs client
#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// Base URL for the API (can be overridden for testing)
    pub base_url: String,
    /// Debug configuration
    pub debug: DebugConfig,
    /// Request timeout in seconds
    pub timeout_secs: u64,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_string(),
            debug: DebugConfig::default(),
            timeout_secs: 30,
        }
    }
}

impl ClientConfig {
    /// Create a config for testing with a custom base URL
    pub fn for_testing(base_url: &str) -> Self {
        Self {
            base_url: base_url.to_string(),
            debug: DebugConfig::enabled(),
            timeout_secs: 5,
        }
    }
}

/// Klafs API client
///
/// Handles authentication and maintains session state for communicating
/// with the Klafs sauna control API.
///
/// # Example
///
/// ```no_run
/// use klafs_api::KlafsClient;
///
/// #[tokio::main]
/// async fn main() -> Result<(), Box<dyn std::error::Error>> {
///     let client = KlafsClient::new()?;
///     client.login("your_username", "password").await?;
///
///     let status = client.get_status("sauna-uuid").await?;
///     println!("Target temperature: {}°C", status.target_temperature());
///     Ok(())
/// }
/// ```
pub struct KlafsClient {
    client: Client,
    cookie_jar: Arc<Jar>,
    base_url: Url,
    debugger: Arc<HttpDebugger>,
}

impl std::fmt::Debug for KlafsClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KlafsClient")
            .field("base_url", &self.base_url.as_str())
            .field("is_logged_in", &self.is_logged_in())
            .finish()
    }
}

impl KlafsClient {
    /// Create a new Klafs client with default configuration
    pub fn new() -> Result<Self> {
        Self::with_config(ClientConfig::default())
    }

    /// Create a new Klafs client with custom configuration
    ///
    /// # Errors
    ///
    /// Returns `KlafsError::InvalidParameter` if the base URL is not a valid URL.
    pub fn with_config(config: ClientConfig) -> Result<Self> {
        let base_url =
            config
                .base_url
                .parse::<Url>()
                .map_err(|e| KlafsError::InvalidParameter {
                    message: format!("Invalid base URL '{}': {}", config.base_url, e),
                })?;
        let cookie_jar = Arc::new(Jar::default());

        // Build default headers - X-Requested-With is required for ASP.NET AJAX requests
        let mut default_headers = reqwest::header::HeaderMap::new();
        default_headers.insert(
            "X-Requested-With",
            reqwest::header::HeaderValue::from_static("XMLHttpRequest"),
        );

        let client = Client::builder()
            .cookie_provider(cookie_jar.clone())
            .user_agent(USER_AGENT)
            .default_headers(default_headers)
            .timeout(std::time::Duration::from_secs(config.timeout_secs))
            .build()?;

        Ok(Self {
            client,
            cookie_jar,
            base_url,
            debugger: Arc::new(HttpDebugger::new(config.debug)),
        })
    }

    /// Get the debugger for accessing traffic logs
    pub fn debugger(&self) -> &HttpDebugger {
        &self.debugger
    }

    /// Enable debug logging at runtime
    pub fn enable_debug(&self) {
        self.debugger.enable();
    }

    /// Disable debug logging at runtime
    pub fn disable_debug(&self) {
        self.debugger.disable();
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url.as_str().trim_end_matches('/'), path)
    }

    /// Send a request and read the whole response, recording both for debugging
    async fn execute(&self, request: RequestBuilder) -> Result<Response> {
        let request = request.build()?;
        let body = request
            .body()
            .and_then(|body| body.as_bytes())
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned());
        let request_id = self
            .debugger
            .log_request(
                request.method().as_str(),
                request.url().as_str(),
                request.headers(),
                body.as_deref(),
            )
            .await;

        let timer = Timer::start();
        let result = async {
            let response = self.client.execute(request).await?;
            let status = response.status();
            let headers = response.headers().clone();
            Ok::<_, reqwest::Error>((status, headers, response.text().await?))
        }
        .await;

        match result {
            Ok((status, headers, body)) => {
                self.debugger
                    .log_response(
                        &request_id,
                        status.as_u16(),
                        &headers,
                        Some(&body),
                        timer.elapsed_ms(),
                    )
                    .await;
                Ok(Response { status, body })
            }
            Err(e) => {
                self.debugger.log_error(&request_id, &e.to_string()).await;
                Err(e.into())
            }
        }
    }

    /// Send a command and require the server to confirm it
    async fn post_command<T: Serialize>(&self, path: &str, request: &T) -> Result<()> {
        self.execute(self.client.post(self.url(path)).json(request))
            .await?
            .check_command()
    }

    /// Login to the Klafs API
    ///
    /// This authenticates with the Klafs server and establishes a session.
    /// The session cookie is stored automatically for subsequent requests.
    ///
    /// # Arguments
    ///
    /// * `username` - Username for the Klafs account (not the email address)
    /// * `password` - Password for the Klafs account
    ///
    /// # Errors
    ///
    /// Returns `KlafsError::AuthenticationFailed` if credentials are invalid.
    /// Returns `KlafsError::AccountLocked` if the server says the account is locked.
    ///
    /// # Warning
    ///
    /// Klafs locks accounts after 3 failed login attempts! Do not retry after
    /// `AuthenticationFailed` without new credentials.
    #[instrument(skip(self, password), fields(username = %username))]
    pub async fn login(&self, username: &str, password: &str) -> Result<()> {
        info!("Logging in as {}", username);
        let login_url = self.url("/Account/Login");

        let login_page = self.execute(self.client.get(&login_url)).await?;
        if !login_page.status.is_success() {
            return Err(login_page.http_error());
        }

        let mut form_params = vec![
            ("UserName", username),
            ("Password", password),
            ("RememberMe", "false"),
        ];
        // The token is optional - Klafs may not require it
        let token = self.extract_verification_token(&login_page.body).ok();
        if let Some(ref token) = token {
            form_params.push(("__RequestVerificationToken", token));
        }

        let previous_cookie = self.auth_cookie();
        let response = self
            .execute(self.client.post(&login_url).form(&form_params))
            .await?;

        if let Some(message) = response.login_rejection() {
            return Err(if is_account_locked(&message) {
                KlafsError::AccountLocked
            } else {
                KlafsError::AuthenticationFailed { message }
            });
        }
        if !response.status.is_success() {
            return Err(response.http_error());
        }

        // A cookie left over from an earlier login does not prove that this one worked
        let cookie = self.auth_cookie();
        if cookie.is_none() || cookie == previous_cookie {
            return Err(KlafsError::AuthenticationFailed {
                message: "No authentication cookie received".to_string(),
            });
        }

        info!("Login successful");
        Ok(())
    }

    /// Get the current status of a sauna
    #[instrument(skip(self), fields(sauna_id = %sauna_id))]
    pub async fn get_status(&self, sauna_id: &str) -> Result<SaunaStatus> {
        Self::validate_sauna_id(sauna_id)?;
        debug!("Getting status for sauna {}", sauna_id);

        let url = self.url(&format!("/SaunaApp/GetData?id={}", sauna_id));
        let json = self.execute(self.client.get(url)).await?.check_json()?;
        let status: SaunaStatus = serde_json::from_value(json)?;

        if !status.sauna_id.eq_ignore_ascii_case(sauna_id) {
            return Err(KlafsError::UnexpectedResponse {
                message: format!("Klafs sent the status of sauna {}", status.sauna_id),
            });
        }

        debug!(
            "Sauna {} status: connected={}, powered={}",
            sauna_id, status.is_connected, status.is_powered_on
        );
        Ok(status)
    }

    /// List all saunas registered to the account
    #[instrument(skip(self))]
    pub async fn list_saunas(&self) -> Result<Vec<SaunaInfo>> {
        debug!("Fetching list of saunas");

        let response = self
            .execute(self.client.get(self.url("/SaunaApp/ChangeSettings")))
            .await?;
        response.check_page()?;
        let saunas = self.extract_saunas_from_html(&response.body)?;

        info!("Found {} sauna(s)", saunas.len());
        Ok(saunas)
    }

    /// Power on the sauna immediately or at a scheduled time
    ///
    /// # Arguments
    ///
    /// * `sauna_id` - UUID of the sauna
    /// * `pin` - PIN code for power control
    /// * `schedule` - Optional (hour, minute) to schedule start instead of immediate
    ///
    /// # Errors
    ///
    /// Returns `KlafsError::SafetyCheckRequired` if nobody has done the safety check of the
    /// cabin since the last session. Returns `KlafsError::InvalidPin` if the PIN is rejected.
    #[instrument(skip(self, pin), fields(sauna_id = %sauna_id))]
    pub async fn power_on(
        &self,
        sauna_id: &str,
        pin: &str,
        schedule: Option<(i32, i32)>,
    ) -> Result<()> {
        Self::validate_sauna_id(sauna_id)?;
        Self::validate_pin(pin)?;

        if let Some((hour, minute)) = schedule {
            info!(
                "Scheduling sauna {} to start at {:02}:{:02}",
                sauna_id, hour, minute
            );
            self.set_selected_time(sauna_id, schedule).await?;
        } else {
            info!("Powering on sauna {} immediately", sauna_id);
        }

        // The API requires all fields, also for an immediate start
        let (sel_hour, sel_min) = schedule.unwrap_or((0, 0));
        self.post_command(
            "/SaunaApp/StartCabin",
            &PowerControlRequest {
                id: sauna_id.to_string(),
                pin: pin.to_string(),
                time_selected: schedule.is_some(),
                sel_hour,
                sel_min,
            },
        )
        .await?;

        info!("Sauna {} accepted the start", sauna_id);
        Ok(())
    }

    /// Power off the sauna
    ///
    /// Note: PIN is not required for power off
    ///
    /// # Arguments
    ///
    /// * `sauna_id` - UUID of the sauna
    #[instrument(skip(self), fields(sauna_id = %sauna_id))]
    pub async fn power_off(&self, sauna_id: &str) -> Result<()> {
        Self::validate_sauna_id(sauna_id)?;
        info!("Powering off sauna {}", sauna_id);

        self.post_command(
            "/SaunaApp/StopCabin",
            &StopCabinRequest {
                id: sauna_id.to_string(),
            },
        )
        .await?;

        info!("Sauna {} powered off", sauna_id);
        Ok(())
    }

    /// Set the operating mode
    ///
    /// # Arguments
    ///
    /// * `sauna_id` - UUID of the sauna
    /// * `mode` - The mode to set (Sauna, Sanarium, or Infrared)
    #[instrument(skip(self), fields(sauna_id = %sauna_id, mode = ?mode))]
    pub async fn set_mode(&self, sauna_id: &str, mode: SaunaMode) -> Result<()> {
        Self::validate_sauna_id(sauna_id)?;

        self.post_command(
            "/SaunaApp/SetMode",
            &SetModeRequest {
                id: sauna_id.to_string(),
                selected_mode: mode.into(),
            },
        )
        .await?;

        info!("Mode set to {:?}", mode);
        Ok(())
    }

    /// Set the target temperature for the currently selected mode
    ///
    /// # Arguments
    ///
    /// * `sauna_id` - UUID of the sauna
    /// * `temperature` - Target temperature in °C
    ///   - Sauna mode: 10-100°C
    ///   - Sanarium mode: 40-75°C
    #[instrument(skip(self), fields(sauna_id = %sauna_id, temperature = %temperature))]
    pub async fn set_temperature(&self, sauna_id: &str, temperature: i32) -> Result<()> {
        self.configure(
            sauna_id,
            &SaunaSettings {
                temperature: Some(temperature),
                ..Default::default()
            },
        )
        .await
    }

    /// Set the humidity level (Sanarium mode only)
    ///
    /// # Arguments
    ///
    /// * `sauna_id` - UUID of the sauna
    /// * `level` - Humidity level (1-10)
    #[instrument(skip(self), fields(sauna_id = %sauna_id, level = %level))]
    pub async fn set_humidity(&self, sauna_id: &str, level: i32) -> Result<()> {
        self.configure(
            sauna_id,
            &SaunaSettings {
                humidity_level: Some(level),
                ..Default::default()
            },
        )
        .await
    }

    /// Set the scheduled start time
    ///
    /// # Arguments
    ///
    /// * `sauna_id` - UUID of the sauna
    /// * `hour` - Start hour (0-23)
    /// * `minute` - Start minute (0-59)
    #[instrument(skip(self), fields(sauna_id = %sauna_id, hour = %hour, minute = %minute))]
    pub async fn set_start_time(&self, sauna_id: &str, hour: i32, minute: i32) -> Result<()> {
        self.set_selected_time(sauna_id, Some((hour, minute))).await
    }

    /// Set or clear the scheduled start time without starting the sauna
    ///
    /// This uses the SetSelectedTime endpoint to configure scheduling
    /// without immediately powering on the sauna.
    ///
    /// # Arguments
    ///
    /// * `sauna_id` - UUID of the sauna
    /// * `time` - `Some((hour, minute))` to set schedule, `None` to clear
    #[instrument(skip(self), fields(sauna_id = %sauna_id))]
    pub async fn set_selected_time(&self, sauna_id: &str, time: Option<(i32, i32)>) -> Result<()> {
        Self::validate_sauna_id(sauna_id)?;
        if let Some(time) = time {
            Self::validate_time(time)?;
        }

        let (hours, minutes) = time.unwrap_or((0, 0));
        self.post_command(
            "/SaunaApp/SetSelectedTime",
            &SetSelectedTimeRequest {
                id: sauna_id.to_string(),
                time_set: time.is_some(),
                hours,
                minutes,
            },
        )
        .await?;

        match time {
            Some((hour, minute)) => info!("Scheduled time set to {:02}:{:02}", hour, minute),
            None => info!("Scheduled time cleared"),
        }
        Ok(())
    }

    /// Control the main cabin light
    ///
    /// # Arguments
    ///
    /// * `sauna_id` - UUID of the sauna
    /// * `on` - Whether to turn the light on or off
    /// * `brightness` - Brightness level (1-10), only used when turning on
    #[instrument(skip(self), fields(sauna_id = %sauna_id))]
    pub async fn set_light(&self, sauna_id: &str, on: bool, brightness: Option<i32>) -> Result<()> {
        self.set_light_internal(sauna_id, LightType::Main, on, brightness)
            .await
    }

    /// Control the sunset light
    ///
    /// # Arguments
    ///
    /// * `sauna_id` - UUID of the sauna
    /// * `on` - Whether to turn the light on or off
    /// * `brightness` - Brightness level (1-10), only used when turning on
    #[instrument(skip(self), fields(sauna_id = %sauna_id))]
    pub async fn set_sunset(
        &self,
        sauna_id: &str,
        on: bool,
        brightness: Option<i32>,
    ) -> Result<()> {
        self.set_light_internal(sauna_id, LightType::Sunset, on, brightness)
            .await
    }

    async fn set_light_internal(
        &self,
        sauna_id: &str,
        light_type: LightType,
        on: bool,
        brightness: Option<i32>,
    ) -> Result<()> {
        Self::validate_sauna_id(sauna_id)?;
        let brightness = brightness.unwrap_or(10);
        validate_range!(brightness, 1, 10, "Brightness");

        self.post_command(
            "/SaunaApp/LightChange",
            &LightChangeRequest {
                id: sauna_id.to_string(),
                light_id: light_type.into(),
                on_off: on,
                brightness,
                color: 0,
            },
        )
        .await?;

        info!(
            "{:?} light turned {}",
            light_type,
            if on { "on" } else { "off" }
        );
        Ok(())
    }

    // NOTE: SetBathingTime API endpoint exists but doesn't actually work.
    // The API accepts the request and returns success, but the sauna doesn't
    // change its bathing time. This appears to be a server-side bug.

    /// Change several settings at once
    ///
    /// All values are checked against the requested mode, or else the current one, before the
    /// first is sent, so an invalid combination changes nothing. The server has no working
    /// endpoint for a combined change, so the settings are then sent one by one: if the
    /// connection fails in between, the earlier ones stay applied.
    ///
    /// # Arguments
    ///
    /// * `sauna_id` - UUID of the sauna
    /// * `settings` - The settings to change; `None` fields are left alone
    #[instrument(skip(self), fields(sauna_id = %sauna_id))]
    pub async fn configure(&self, sauna_id: &str, settings: &SaunaSettings) -> Result<()> {
        Self::validate_sauna_id(sauna_id)?;
        let SaunaSettings {
            mode,
            temperature,
            humidity_level,
            start_time,
        } = *settings;

        if *settings == SaunaSettings::default() {
            return Err(KlafsError::InvalidParameter {
                message: "No configuration changes specified".to_string(),
            });
        }
        if let Some(temperature) = temperature {
            Self::validate_temperature(temperature)?;
        }
        if let Some(level) = humidity_level {
            Self::validate_humidity_level(level)?;
        }
        if let Some(time) = start_time {
            Self::validate_time(time)?;
        }
        if temperature.is_some() || humidity_level.is_some() {
            // The status can lag behind a mode change, so do not read back a mode set here
            let is_sanarium = match mode {
                Some(mode) => mode == SaunaMode::Sanarium,
                None => self.get_status(sauna_id).await?.sanarium_selected,
            };
            if let (Some(temperature), true) = (temperature, is_sanarium) {
                Self::validate_sanarium_temperature(temperature)?;
            }
            if humidity_level.is_some() && !is_sanarium {
                return Err(KlafsError::InvalidParameter {
                    message:
                        "Humidity can only be set in Sanarium mode. Use 'set-mode sanarium' first."
                            .to_string(),
                });
            }
        }

        if let Some(mode) = mode {
            self.set_mode(sauna_id, mode).await?;
        }
        if let Some(temperature) = temperature {
            self.post_command(
                "/SaunaApp/ChangeTemperature",
                &SetTemperatureRequest {
                    id: sauna_id.to_string(),
                    temperature,
                },
            )
            .await?;
            info!("Temperature set to {}°C", temperature);
        }
        if let Some(level) = humidity_level {
            self.post_command(
                "/SaunaApp/ChangeHumLevel",
                &SetHumidityRequest {
                    id: sauna_id.to_string(),
                    level,
                },
            )
            .await?;
            info!("Humidity level set to {}", level);
        }
        if start_time.is_some() {
            self.set_selected_time(sauna_id, start_time).await?;
        }
        Ok(())
    }

    /// Check if the client has a session cookie from a successful login
    ///
    /// The server may have expired the session in the meantime.
    pub fn is_logged_in(&self) -> bool {
        self.auth_cookie().is_some()
    }

    fn auth_cookie(&self) -> Option<String> {
        let cookies = self.cookie_jar.cookies(&self.base_url)?;
        cookies
            .to_str()
            .ok()?
            .split("; ")
            .filter_map(|cookie| cookie.split_once('='))
            .find(|(name, value)| *name == AUTH_COOKIE_NAME && !value.is_empty())
            .map(|(_, value)| value.to_string())
    }

    /// Extract sauna information from the ChangeSettings HTML page
    fn extract_saunas_from_html(&self, html: &str) -> Result<Vec<SaunaInfo>> {
        let document = Html::parse_document(html);
        let mut saunas = Vec::new();

        // Look for table rows with sauna data
        let row_selector = Selector::parse("tr.iw-sauna-webgrid-row-style").unwrap();

        for row in document.select(&row_selector) {
            let id = row
                .value()
                .attr("data-sauna-id")
                .or_else(|| row.value().attr("data-id"))
                .filter(|id| Self::is_guid(id))
                .map(|s| s.to_string());

            let id = id.or_else(|| {
                let text = row.text().collect::<String>();
                Self::extract_guid(&text)
            });

            let id = id.or_else(|| {
                let input_selector = Selector::parse("input[type='hidden']").unwrap();
                row.select(&input_selector)
                    .filter_map(|input| input.value().attr("value"))
                    .find(|value| Self::is_guid(value))
                    .map(|value| value.to_string())
            });

            // Skipping a row could leave one sauna, which would then be auto-selected
            let id = id.ok_or_else(Self::unreadable_sauna_list)?;
            let name = Self::extract_sauna_name(&row).unwrap_or_else(|| id.clone());

            debug!("Found sauna: {} ({})", name, id);
            saunas.push(SaunaInfo { id, name });
        }

        let id_labels = Selector::parse("[id*='lblsaunaId']").unwrap();
        if document.select(&id_labels).count() > saunas.len() {
            return Err(Self::unreadable_sauna_list());
        }

        // Fallback: try alternative selectors
        if saunas.is_empty() {
            let alt_selector = Selector::parse("[data-sauna-id], [data-saunaid]").unwrap();
            for element in document.select(&alt_selector) {
                let id = element
                    .value()
                    .attr("data-sauna-id")
                    .or_else(|| element.value().attr("data-saunaid"))
                    .map(|s| s.to_string());

                let name = element.text().collect::<String>().trim().to_string();
                let name = if name.is_empty() {
                    element.value().attr("title").map(|s| s.to_string())
                } else {
                    Some(name)
                };

                if let (Some(id), Some(name)) = (id, name)
                    && !name.is_empty()
                {
                    saunas.push(SaunaInfo { id, name });
                }
            }
        }

        Ok(saunas)
    }

    fn unreadable_sauna_list() -> KlafsError {
        KlafsError::UnexpectedResponse {
            message: "Could not read every sauna in the list. Klafs may have changed the page."
                .to_string(),
        }
    }

    fn extract_sauna_name(row: &scraper::ElementRef) -> Option<String> {
        let label_selectors = [
            "[id*='lbldeviceName']",
            "td.sauna-name",
            "td:first-child",
            ".sauna-label",
            "label",
            "span.name",
        ];

        for selector_str in label_selectors {
            if let Ok(selector) = Selector::parse(selector_str)
                && let Some(element) = row.select(&selector).next()
            {
                let text = element.text().collect::<String>();
                let text = text.trim();
                if !text.is_empty() && !Self::is_guid(text) {
                    return Some(text.to_string());
                }
            }
        }

        let all_text = row.text().collect::<Vec<_>>();
        for text in all_text {
            let text = text.trim();
            if !text.is_empty() && !Self::is_guid(text) && text.len() > 2 {
                return Some(text.to_string());
            }
        }

        None
    }

    fn is_guid(s: &str) -> bool {
        // Also accepts notations without hyphens, which the server does not know
        s.len() == 36 && uuid::Uuid::parse_str(s).is_ok()
    }

    /// Validate that a sauna ID is a valid UUID format
    pub fn validate_sauna_id(sauna_id: &str) -> Result<()> {
        if !Self::is_guid(sauna_id) {
            return Err(KlafsError::InvalidParameter {
                message: format!(
                    "Invalid sauna ID format '{}'. Expected a UUID (e.g., 364cc9db-86f1-49d1-86cd-f6ef9b20a490)",
                    sauna_id
                ),
            });
        }
        Ok(())
    }

    /// Validate PIN format (must be exactly 4 digits)
    pub fn validate_pin(pin: &str) -> Result<()> {
        if pin.len() != 4 || !pin.chars().all(|c| c.is_ascii_digit()) {
            return Err(KlafsError::InvalidParameter {
                message: "PIN must be exactly 4 digits".to_string(),
            });
        }
        Ok(())
    }

    fn validate_temperature(temperature: i32) -> Result<()> {
        validate_range!(temperature, 10, 100, "Temperature (°C)");
        Ok(())
    }

    fn validate_sanarium_temperature(temperature: i32) -> Result<()> {
        validate_range!(temperature, 40, 75, "Sanarium temperature (°C)");
        Ok(())
    }

    fn validate_humidity_level(level: i32) -> Result<()> {
        validate_range!(level, 1, 10, "Humidity level");
        Ok(())
    }

    fn validate_hour(hour: i32) -> Result<()> {
        validate_range!(hour, 0, 23, "Hour");
        Ok(())
    }

    fn validate_minute(minute: i32) -> Result<()> {
        validate_range!(minute, 0, 59, "Minute");
        Ok(())
    }

    fn validate_time((hour, minute): (i32, i32)) -> Result<()> {
        Self::validate_hour(hour)?;
        Self::validate_minute(minute)
    }

    fn extract_guid(text: &str) -> Option<String> {
        let guid_pattern = regex_lite::Regex::new(
            r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}",
        )
        .ok()?;

        guid_pattern.find(text).map(|m| m.as_str().to_lowercase())
    }

    fn extract_verification_token(&self, html: &str) -> Result<String> {
        let document = Html::parse_document(html);

        let input_selector = Selector::parse("input").unwrap();
        for element in document.select(&input_selector) {
            let name_or_id = element
                .value()
                .attr("name")
                .or_else(|| element.value().attr("id"));
            if let Some(name) = name_or_id
                && name.to_lowercase().contains("requestverificationtoken")
                && let Some(value) = element.value().attr("value")
            {
                return Ok(value.to_string());
            }
        }

        let meta_selector = Selector::parse("meta").unwrap();
        for element in document.select(&meta_selector) {
            let name_or_id = element
                .value()
                .attr("name")
                .or_else(|| element.value().attr("id"));
            if let Some(name) = name_or_id
                && name.to_lowercase().contains("requestverificationtoken")
                && let Some(value) = element.value().attr("content")
            {
                return Ok(value.to_string());
            }
        }

        let patterns = [
            r#"(?i)name=["']__requestverificationtoken["'][^>]*value=["']([^"']+)["']"#,
            r#"(?i)content=["']([^"']+)["'][^>]*name=["']__requestverificationtoken["']"#,
            r#"(?i)__requestverificationtoken["']\s*[:=]\s*["']([^"']+)["']"#,
        ];

        for pattern in patterns {
            if let Ok(regex) = regex_lite::Regex::new(pattern)
                && let Some(captures) = regex.captures(html)
                && let Some(value) = captures.get(1)
            {
                return Ok(value.as_str().to_string());
            }
        }

        Err(KlafsError::VerificationTokenNotFound)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_client_creation() {
        let client = KlafsClient::new().unwrap();
        assert!(!client.is_logged_in());
    }

    #[test]
    fn test_client_with_config() {
        let config = ClientConfig::for_testing("http://localhost:8080");
        let client = KlafsClient::with_config(config).unwrap();
        assert!(!client.is_logged_in());
        assert!(client.debugger().is_enabled());
    }

    #[test]
    fn test_extract_verification_token() {
        let client = KlafsClient::new().unwrap();

        let html = r#"
            <html>
                <body>
                    <form>
                        <input name="__RequestVerificationToken" type="hidden" value="test-token-123" />
                    </form>
                </body>
            </html>
        "#;

        let token = client.extract_verification_token(html).unwrap();
        assert_eq!(token, "test-token-123");
    }

    #[test]
    fn test_extract_verification_token_not_found() {
        let client = KlafsClient::new().unwrap();
        let html = "<html><body>No token here</body></html>";

        let result = client.extract_verification_token(html);
        assert!(matches!(result, Err(KlafsError::VerificationTokenNotFound)));
    }

    #[test]
    fn test_extract_verification_token_from_script() {
        let client = KlafsClient::new().unwrap();
        let html = r#"
            <html>
                <head>
                    <script>
                        window.config = {"__RequestVerificationToken":"script-token-456"};
                    </script>
                </head>
            </html>
        "#;

        let token = client.extract_verification_token(html).unwrap();
        assert_eq!(token, "script-token-456");
    }

    #[test]
    fn test_extract_verification_token_from_id() {
        let client = KlafsClient::new().unwrap();
        let html = r#"
            <html>
                <body>
                    <input id="__RequestVerificationToken" type="hidden" value="id-token-789" />
                </body>
            </html>
        "#;

        let token = client.extract_verification_token(html).unwrap();
        assert_eq!(token, "id-token-789");
    }

    #[test]
    fn test_is_guid() {
        assert!(KlafsClient::is_guid("364cc9db-86f1-49d1-86cd-f6ef9b20a490"));
        assert!(KlafsClient::is_guid("00000000-0000-0000-0000-000000000000"));
        assert!(KlafsClient::is_guid("AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE"));

        assert!(!KlafsClient::is_guid("not-a-guid"));
        assert!(!KlafsClient::is_guid("364cc9db-86f1-49d1-86cd"));
        assert!(!KlafsClient::is_guid(
            "364cc9db-86f1-49d1-86cd-f6ef9b20a490-extra"
        ));
        assert!(!KlafsClient::is_guid(
            "364cc9db_86f1_49d1_86cd_f6ef9b20a490"
        ));
    }

    #[test]
    fn test_extract_guid() {
        assert_eq!(
            KlafsClient::extract_guid("Sauna ID: 364cc9db-86f1-49d1-86cd-f6ef9b20a490"),
            Some("364cc9db-86f1-49d1-86cd-f6ef9b20a490".to_string())
        );

        assert_eq!(KlafsClient::extract_guid("No GUID here"), None);

        let text = "First: 11111111-1111-1111-1111-111111111111, Second: 22222222-2222-2222-2222-222222222222";
        assert_eq!(
            KlafsClient::extract_guid(text),
            Some("11111111-1111-1111-1111-111111111111".to_string())
        );
    }

    #[test]
    fn test_extract_saunas_from_html() {
        let client = KlafsClient::new().unwrap();

        let html = r#"
            <html>
                <body>
                    <table>
                        <tr class="iw-sauna-webgrid-row-style" data-sauna-id="364cc9db-86f1-49d1-86cd-f6ef9b20a490">
                            <td class="sauna-name">My Sauna</td>
                        </tr>
                    </table>
                </body>
            </html>
        "#;

        let saunas = client.extract_saunas_from_html(html).unwrap();
        assert_eq!(saunas.len(), 1);
        assert_eq!(saunas[0].id, "364cc9db-86f1-49d1-86cd-f6ef9b20a490");
        assert_eq!(saunas[0].name, "My Sauna");
    }

    // ===== Validation Unit Tests =====

    #[test]
    fn test_validate_sauna_id_valid() {
        assert!(KlafsClient::validate_sauna_id("364cc9db-86f1-49d1-86cd-f6ef9b20a490").is_ok());
        assert!(KlafsClient::validate_sauna_id("00000000-0000-0000-0000-000000000000").is_ok());
        assert!(KlafsClient::validate_sauna_id("AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE").is_ok());
    }

    #[test]
    fn test_validate_sauna_id_invalid() {
        assert!(KlafsClient::validate_sauna_id("").is_err());
        assert!(KlafsClient::validate_sauna_id("not-a-uuid").is_err());
        assert!(KlafsClient::validate_sauna_id("364cc9db-86f1-49d1").is_err());
        assert!(
            KlafsClient::validate_sauna_id("364cc9db-86f1-49d1-86cd-f6ef9b20a490-extra").is_err()
        );
    }

    #[test]
    fn test_validate_pin_valid() {
        assert!(KlafsClient::validate_pin("1234").is_ok());
        assert!(KlafsClient::validate_pin("0000").is_ok());
        assert!(KlafsClient::validate_pin("9999").is_ok());
    }

    #[test]
    fn test_validate_pin_invalid() {
        // Too short
        assert!(KlafsClient::validate_pin("123").is_err());
        // Too long
        assert!(KlafsClient::validate_pin("12345").is_err());
        // Non-numeric
        assert!(KlafsClient::validate_pin("abcd").is_err());
        assert!(KlafsClient::validate_pin("12a4").is_err());
        // Empty
        assert!(KlafsClient::validate_pin("").is_err());
        // Special characters
        assert!(KlafsClient::validate_pin("12-4").is_err());
    }

    #[test]
    fn test_validate_temperature_valid() {
        assert!(KlafsClient::validate_temperature(10).is_ok());
        assert!(KlafsClient::validate_temperature(50).is_ok());
        assert!(KlafsClient::validate_temperature(100).is_ok());
    }

    #[test]
    fn test_validate_temperature_invalid() {
        assert!(KlafsClient::validate_temperature(9).is_err());
        assert!(KlafsClient::validate_temperature(101).is_err());
        assert!(KlafsClient::validate_temperature(0).is_err());
        assert!(KlafsClient::validate_temperature(-10).is_err());
        assert!(KlafsClient::validate_temperature(150).is_err());
    }

    #[test]
    fn test_validate_sanarium_temperature_valid() {
        assert!(KlafsClient::validate_sanarium_temperature(40).is_ok());
        assert!(KlafsClient::validate_sanarium_temperature(60).is_ok());
        assert!(KlafsClient::validate_sanarium_temperature(75).is_ok());
    }

    #[test]
    fn test_validate_sanarium_temperature_invalid() {
        assert!(KlafsClient::validate_sanarium_temperature(39).is_err());
        assert!(KlafsClient::validate_sanarium_temperature(76).is_err());
        assert!(KlafsClient::validate_sanarium_temperature(10).is_err());
        assert!(KlafsClient::validate_sanarium_temperature(100).is_err());
    }

    #[test]
    fn test_validate_humidity_level_valid() {
        assert!(KlafsClient::validate_humidity_level(1).is_ok());
        assert!(KlafsClient::validate_humidity_level(5).is_ok());
        assert!(KlafsClient::validate_humidity_level(10).is_ok());
    }

    #[test]
    fn test_validate_humidity_level_invalid() {
        assert!(KlafsClient::validate_humidity_level(0).is_err());
        assert!(KlafsClient::validate_humidity_level(11).is_err());
        assert!(KlafsClient::validate_humidity_level(-1).is_err());
        assert!(KlafsClient::validate_humidity_level(100).is_err());
    }

    #[test]
    fn test_validate_hour_valid() {
        assert!(KlafsClient::validate_hour(0).is_ok());
        assert!(KlafsClient::validate_hour(12).is_ok());
        assert!(KlafsClient::validate_hour(23).is_ok());
    }

    #[test]
    fn test_validate_hour_invalid() {
        assert!(KlafsClient::validate_hour(-1).is_err());
        assert!(KlafsClient::validate_hour(24).is_err());
        assert!(KlafsClient::validate_hour(100).is_err());
    }

    #[test]
    fn test_validate_minute_valid() {
        assert!(KlafsClient::validate_minute(0).is_ok());
        assert!(KlafsClient::validate_minute(30).is_ok());
        assert!(KlafsClient::validate_minute(59).is_ok());
    }

    #[test]
    fn test_validate_minute_invalid() {
        assert!(KlafsClient::validate_minute(-1).is_err());
        assert!(KlafsClient::validate_minute(60).is_err());
        assert!(KlafsClient::validate_minute(100).is_err());
    }
}
