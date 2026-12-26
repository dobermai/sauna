//! Integration tests using wiremock for mock HTTP server

use klafs_api::{
    ClientConfig, DebugConfig, KlafsClient, KlafsError, OpStatus, SaunaMode, SaunaSettings,
};
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Load a fixture file
fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!("tests/fixtures/{}", name))
        .unwrap_or_else(|_| panic!("Failed to load fixture: {}", name))
}

/// Create a test client configured to use the mock server
fn create_test_client(mock_server: &MockServer) -> KlafsClient {
    let config = ClientConfig {
        base_url: mock_server.uri(),
        debug: DebugConfig::enabled(),
        timeout_secs: 5,
    };
    KlafsClient::with_config(config).unwrap()
}

mod login_tests {
    use super::*;

    #[tokio::test]
    async fn test_login_success() {
        let mock_server = MockServer::start().await;

        // Mock the login page request
        Mock::given(method("GET"))
            .and(path("/Account/Login"))
            .respond_with(ResponseTemplate::new(200).set_body_string(fixture("login_page.html")))
            .mount(&mock_server)
            .await;

        // Mock the login form submission
        Mock::given(method("POST"))
            .and(path("/Account/Login"))
            .and(body_string_contains("UserName=test%40example.com"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(fixture("login_success.html"))
                    .insert_header("Set-Cookie", ".ASPXAUTH=test-auth-cookie; path=/"),
            )
            .mount(&mock_server)
            .await;

        let client = create_test_client(&mock_server);
        let result = client.login("test@example.com", "password123").await;

        assert!(result.is_ok(), "Login should succeed: {:?}", result);
        assert!(client.is_logged_in());
    }

    #[tokio::test]
    async fn test_login_failure_invalid_credentials() {
        let mock_server = MockServer::start().await;

        // Mock the login page request
        Mock::given(method("GET"))
            .and(path("/Account/Login"))
            .respond_with(ResponseTemplate::new(200).set_body_string(fixture("login_page.html")))
            .mount(&mock_server)
            .await;

        // Mock the login form submission with failure response
        Mock::given(method("POST"))
            .and(path("/Account/Login"))
            .respond_with(ResponseTemplate::new(200).set_body_string(fixture("login_failed.html")))
            .mount(&mock_server)
            .await;

        let client = create_test_client(&mock_server);
        let result = client.login("test@example.com", "wrong-password").await;

        assert!(result.is_err());
        match result {
            Err(KlafsError::AuthenticationFailed { .. }) => {}
            other => panic!("Expected AuthenticationFailed, got: {:?}", other),
        }
    }
}

mod status_tests {
    use super::*;

    async fn setup_logged_in_client(mock_server: &MockServer) -> KlafsClient {
        // Mock login
        Mock::given(method("GET"))
            .and(path("/Account/Login"))
            .respond_with(ResponseTemplate::new(200).set_body_string(fixture("login_page.html")))
            .mount(mock_server)
            .await;

        Mock::given(method("POST"))
            .and(path("/Account/Login"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(fixture("login_success.html"))
                    .insert_header("Set-Cookie", ".ASPXAUTH=test-auth-cookie; path=/"),
            )
            .mount(mock_server)
            .await;

        let client = create_test_client(mock_server);
        client
            .login("test@example.com", "password123")
            .await
            .unwrap();
        client
    }

    #[tokio::test]
    async fn test_get_status() {
        let mock_server = MockServer::start().await;
        let client = setup_logged_in_client(&mock_server).await;

        // Mock the status endpoint
        Mock::given(method("GET"))
            .and(path("/SaunaApp/GetData"))
            .respond_with(ResponseTemplate::new(200).set_body_string(fixture("sauna_status.json")))
            .mount(&mock_server)
            .await;

        let status = client
            .get_status("364cc9db-86f1-49d1-86cd-f6ef9b20a490")
            .await
            .unwrap();

        assert_eq!(status.sauna_id, "364cc9db-86f1-49d1-86cd-f6ef9b20a490");
        assert!(status.is_connected);
        assert!(!status.is_powered_on);
        assert!(status.sanarium_selected);
        assert_eq!(status.selected_sanarium_temperature, 70);
        assert_eq!(status.selected_hum_level, 7);
        assert_eq!(status.current_temperature, 22);
    }

    #[tokio::test]
    async fn test_get_status_powered_on() {
        let mock_server = MockServer::start().await;
        let client = setup_logged_in_client(&mock_server).await;

        Mock::given(method("GET"))
            .and(path("/SaunaApp/GetData"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(fixture("sauna_status_powered_on.json")),
            )
            .mount(&mock_server)
            .await;

        let status = client
            .get_status("364cc9db-86f1-49d1-86cd-f6ef9b20a490")
            .await
            .unwrap();

        assert!(status.is_powered_on);
        assert!(status.sauna_selected);
        assert_eq!(status.op_status, OpStatus::Heating);
        assert_eq!(status.cabin_temperature(), Some(45));
        assert_eq!(status.remaining_bathing_hours, 1);
        assert_eq!(status.remaining_bathing_minutes, 30);
    }

    #[tokio::test]
    async fn test_get_status_session_expired() {
        let mock_server = MockServer::start().await;
        let client = create_test_client(&mock_server);

        Mock::given(method("GET"))
            .and(path("/SaunaApp/GetData"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&mock_server)
            .await;

        let result = client
            .get_status("364cc9db-86f1-49d1-86cd-f6ef9b20a490")
            .await;

        assert!(matches!(result, Err(KlafsError::SessionExpired)));
    }

    #[tokio::test]
    async fn test_get_status_login_required() {
        let mock_server = MockServer::start().await;
        let client = create_test_client(&mock_server);

        let body = fixture("sauna_status.json")
            .replace("\"LoginRequired\": false", "\"LoginRequired\": true");

        Mock::given(method("GET"))
            .and(path("/SaunaApp/GetData"))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .mount(&mock_server)
            .await;

        let result = client
            .get_status("364cc9db-86f1-49d1-86cd-f6ef9b20a490")
            .await;

        assert!(matches!(result, Err(KlafsError::SessionExpired)));
    }
}

mod list_saunas_tests {
    use super::*;

    #[tokio::test]
    async fn test_list_saunas() {
        let mock_server = MockServer::start().await;

        // Setup login mocks
        Mock::given(method("GET"))
            .and(path("/Account/Login"))
            .respond_with(ResponseTemplate::new(200).set_body_string(fixture("login_page.html")))
            .mount(&mock_server)
            .await;

        Mock::given(method("POST"))
            .and(path("/Account/Login"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(fixture("login_success.html"))
                    .insert_header("Set-Cookie", ".ASPXAUTH=test-auth-cookie; path=/"),
            )
            .mount(&mock_server)
            .await;

        // Mock the saunas list endpoint
        Mock::given(method("GET"))
            .and(path("/SaunaApp/ChangeSettings"))
            .respond_with(ResponseTemplate::new(200).set_body_string(fixture("saunas_list.html")))
            .mount(&mock_server)
            .await;

        let client = create_test_client(&mock_server);
        client
            .login("test@example.com", "password123")
            .await
            .unwrap();

        let saunas = client.list_saunas().await.unwrap();

        assert_eq!(saunas.len(), 2);
        assert_eq!(saunas[0].id, "364cc9db-86f1-49d1-86cd-f6ef9b20a490");
        assert_eq!(saunas[0].name, "Home Sauna");
        assert_eq!(saunas[1].id, "a1b2c3d4-e5f6-7890-abcd-ef1234567890");
        assert_eq!(saunas[1].name, "Guest House Sauna");
    }
}

mod power_control_tests {
    use super::*;

    async fn setup_logged_in_client(mock_server: &MockServer) -> KlafsClient {
        Mock::given(method("GET"))
            .and(path("/Account/Login"))
            .respond_with(ResponseTemplate::new(200).set_body_string(fixture("login_page.html")))
            .mount(mock_server)
            .await;

        Mock::given(method("POST"))
            .and(path("/Account/Login"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(fixture("login_success.html"))
                    .insert_header("Set-Cookie", ".ASPXAUTH=test-auth-cookie; path=/"),
            )
            .mount(mock_server)
            .await;

        let client = create_test_client(mock_server);
        client
            .login("test@example.com", "password123")
            .await
            .unwrap();
        client
    }

    #[tokio::test]
    async fn test_power_on_success() {
        let mock_server = MockServer::start().await;
        let client = setup_logged_in_client(&mock_server).await;

        Mock::given(method("POST"))
            .and(path("/SaunaApp/StartCabin"))
            .respond_with(ResponseTemplate::new(200).set_body_string(fixture("power_success.json")))
            .mount(&mock_server)
            .await;

        let result = client
            .power_on("364cc9db-86f1-49d1-86cd-f6ef9b20a490", "1234", None)
            .await;

        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_power_off_success() {
        let mock_server = MockServer::start().await;
        let client = setup_logged_in_client(&mock_server).await;

        Mock::given(method("POST"))
            .and(path("/SaunaApp/StopCabin"))
            .respond_with(ResponseTemplate::new(200).set_body_string(fixture("power_success.json")))
            .mount(&mock_server)
            .await;

        let result = client
            .power_off("364cc9db-86f1-49d1-86cd-f6ef9b20a490")
            .await;

        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_power_on_invalid_pin() {
        let mock_server = MockServer::start().await;
        let client = setup_logged_in_client(&mock_server).await;

        Mock::given(method("POST"))
            .and(path("/SaunaApp/StartCabin"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(fixture("power_invalid_pin.json")),
            )
            .mount(&mock_server)
            .await;

        // Use a valid 4-digit PIN format - server will reject it as wrong
        let result = client
            .power_on("364cc9db-86f1-49d1-86cd-f6ef9b20a490", "0000", None)
            .await;

        assert!(matches!(result, Err(KlafsError::InvalidPin)));
    }

    #[tokio::test]
    async fn test_power_on_scheduled() {
        let mock_server = MockServer::start().await;
        let client = setup_logged_in_client(&mock_server).await;

        // When scheduling, power_on first calls SetSelectedTime
        Mock::given(method("POST"))
            .and(path("/SaunaApp/SetSelectedTime"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"success": true}"#))
            .mount(&mock_server)
            .await;

        // Then it calls StartCabin
        Mock::given(method("POST"))
            .and(path("/SaunaApp/StartCabin"))
            .and(body_string_contains("\"time_selected\":true"))
            .and(body_string_contains("\"sel_hour\":18"))
            .and(body_string_contains("\"sel_min\":30"))
            .respond_with(ResponseTemplate::new(200).set_body_string(fixture("power_success.json")))
            .mount(&mock_server)
            .await;

        let result = client
            .power_on(
                "364cc9db-86f1-49d1-86cd-f6ef9b20a490",
                "1234",
                Some((18, 30)),
            )
            .await;

        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_power_on_schedule_validation() {
        let client = KlafsClient::new().unwrap();

        // Invalid hour (too high)
        let result = client
            .power_on(
                "364cc9db-86f1-49d1-86cd-f6ef9b20a490",
                "1234",
                Some((25, 30)),
            )
            .await;
        assert!(matches!(result, Err(KlafsError::InvalidParameter { .. })));

        // Invalid minute (too high)
        let result = client
            .power_on(
                "364cc9db-86f1-49d1-86cd-f6ef9b20a490",
                "1234",
                Some((18, 60)),
            )
            .await;
        assert!(matches!(result, Err(KlafsError::InvalidParameter { .. })));
    }
}

mod control_tests {
    use super::*;

    async fn setup_logged_in_client(mock_server: &MockServer) -> KlafsClient {
        Mock::given(method("GET"))
            .and(path("/Account/Login"))
            .respond_with(ResponseTemplate::new(200).set_body_string(fixture("login_page.html")))
            .mount(mock_server)
            .await;

        Mock::given(method("POST"))
            .and(path("/Account/Login"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(fixture("login_success.html"))
                    .insert_header("Set-Cookie", ".ASPXAUTH=test-auth-cookie; path=/"),
            )
            .mount(mock_server)
            .await;

        let client = create_test_client(mock_server);
        client
            .login("test@example.com", "password123")
            .await
            .unwrap();
        client
    }

    #[tokio::test]
    async fn test_set_mode() {
        let mock_server = MockServer::start().await;
        let client = setup_logged_in_client(&mock_server).await;

        Mock::given(method("POST"))
            .and(path("/SaunaApp/SetMode"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"success": true}"#))
            .mount(&mock_server)
            .await;

        let result = client
            .set_mode("364cc9db-86f1-49d1-86cd-f6ef9b20a490", SaunaMode::Sauna)
            .await;

        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_set_mode_api_error() {
        let mock_server = MockServer::start().await;
        let client = setup_logged_in_client(&mock_server).await;

        Mock::given(method("POST"))
            .and(path("/SaunaApp/SetMode"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(
                    r#"{"success": false, "errorMessage": "Mode change rejected"}"#,
                ),
            )
            .mount(&mock_server)
            .await;

        let result = client
            .set_mode("364cc9db-86f1-49d1-86cd-f6ef9b20a490", SaunaMode::Sanarium)
            .await;

        assert!(matches!(result, Err(KlafsError::ApiError { .. })));
    }

    #[tokio::test]
    async fn test_set_temperature() {
        let mock_server = MockServer::start().await;
        let client = setup_logged_in_client(&mock_server).await;

        Mock::given(method("GET"))
            .and(path("/SaunaApp/GetData"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(fixture("sauna_status_sauna_mode.json")),
            )
            .mount(&mock_server)
            .await;

        Mock::given(method("POST"))
            .and(path("/SaunaApp/ChangeTemperature"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"success": true}"#))
            .mount(&mock_server)
            .await;

        let result = client
            .set_temperature("364cc9db-86f1-49d1-86cd-f6ef9b20a490", 85)
            .await;

        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_set_temperature_invalid_range() {
        let client = KlafsClient::new().unwrap();

        // Temperature too low
        let result = client
            .set_temperature("364cc9db-86f1-49d1-86cd-f6ef9b20a490", 5)
            .await;
        assert!(matches!(result, Err(KlafsError::InvalidParameter { .. })));

        // Temperature too high
        let result = client
            .set_temperature("364cc9db-86f1-49d1-86cd-f6ef9b20a490", 150)
            .await;
        assert!(matches!(result, Err(KlafsError::InvalidParameter { .. })));
    }

    #[tokio::test]
    async fn test_set_humidity() {
        let mock_server = MockServer::start().await;
        let client = setup_logged_in_client(&mock_server).await;

        // Mock status check (must be in Sanarium mode)
        Mock::given(method("GET"))
            .and(path("/SaunaApp/GetData"))
            .respond_with(ResponseTemplate::new(200).set_body_string(fixture("sauna_status.json")))
            .mount(&mock_server)
            .await;

        Mock::given(method("POST"))
            .and(path("/SaunaApp/ChangeHumLevel"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"success": true}"#))
            .mount(&mock_server)
            .await;

        let result = client
            .set_humidity("364cc9db-86f1-49d1-86cd-f6ef9b20a490", 7)
            .await;

        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_set_humidity_not_in_sanarium_mode() {
        let mock_server = MockServer::start().await;
        let client = setup_logged_in_client(&mock_server).await;

        // Mock status check returning Sauna mode (not Sanarium)
        Mock::given(method("GET"))
            .and(path("/SaunaApp/GetData"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(fixture("sauna_status_sauna_mode.json")),
            )
            .mount(&mock_server)
            .await;

        let result = client
            .set_humidity("364cc9db-86f1-49d1-86cd-f6ef9b20a490", 7)
            .await;

        assert!(matches!(result, Err(KlafsError::InvalidParameter { .. })));
        if let Err(KlafsError::InvalidParameter { message }) = result {
            assert!(message.contains("Sanarium mode"));
        }
    }

    #[tokio::test]
    async fn test_set_humidity_invalid_range() {
        let client = KlafsClient::new().unwrap();

        // Level too low
        let result = client
            .set_humidity("364cc9db-86f1-49d1-86cd-f6ef9b20a490", 0)
            .await;
        assert!(matches!(result, Err(KlafsError::InvalidParameter { .. })));

        // Level too high
        let result = client
            .set_humidity("364cc9db-86f1-49d1-86cd-f6ef9b20a490", 11)
            .await;
        assert!(matches!(result, Err(KlafsError::InvalidParameter { .. })));
    }

    #[tokio::test]
    async fn test_set_start_time() {
        let mock_server = MockServer::start().await;
        let client = setup_logged_in_client(&mock_server).await;

        // set_start_time now delegates to set_selected_time which uses SetSelectedTime endpoint
        Mock::given(method("POST"))
            .and(path("/SaunaApp/SetSelectedTime"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"success": true}"#))
            .mount(&mock_server)
            .await;

        let result = client
            .set_start_time("364cc9db-86f1-49d1-86cd-f6ef9b20a490", 18, 30)
            .await;

        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_set_start_time_invalid() {
        let client = KlafsClient::new().unwrap();

        // Invalid hour
        let result = client
            .set_start_time("364cc9db-86f1-49d1-86cd-f6ef9b20a490", 25, 30)
            .await;
        assert!(matches!(result, Err(KlafsError::InvalidParameter { .. })));

        // Invalid minute
        let result = client
            .set_start_time("364cc9db-86f1-49d1-86cd-f6ef9b20a490", 18, 60)
            .await;
        assert!(matches!(result, Err(KlafsError::InvalidParameter { .. })));
    }

    #[tokio::test]
    async fn test_set_selected_time() {
        let mock_server = MockServer::start().await;
        let client = setup_logged_in_client(&mock_server).await;

        Mock::given(method("POST"))
            .and(path("/SaunaApp/SetSelectedTime"))
            .and(body_string_contains("\"time_set\":true"))
            .and(body_string_contains("\"hours\":18"))
            .and(body_string_contains("\"minutes\":30"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"success": true}"#))
            .mount(&mock_server)
            .await;

        let result = client
            .set_selected_time("364cc9db-86f1-49d1-86cd-f6ef9b20a490", Some((18, 30)))
            .await;

        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_set_selected_time_clear() {
        let mock_server = MockServer::start().await;
        let client = setup_logged_in_client(&mock_server).await;

        Mock::given(method("POST"))
            .and(path("/SaunaApp/SetSelectedTime"))
            .and(body_string_contains("\"time_set\":false"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"success": true}"#))
            .mount(&mock_server)
            .await;

        let result = client
            .set_selected_time("364cc9db-86f1-49d1-86cd-f6ef9b20a490", None)
            .await;

        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_set_selected_time_invalid() {
        let client = KlafsClient::new().unwrap();

        // Invalid hour
        let result = client
            .set_selected_time("364cc9db-86f1-49d1-86cd-f6ef9b20a490", Some((25, 30)))
            .await;
        assert!(matches!(result, Err(KlafsError::InvalidParameter { .. })));

        // Invalid minute
        let result = client
            .set_selected_time("364cc9db-86f1-49d1-86cd-f6ef9b20a490", Some((18, 60)))
            .await;
        assert!(matches!(result, Err(KlafsError::InvalidParameter { .. })));
    }

    #[tokio::test]
    async fn test_configure() {
        let mock_server = MockServer::start().await;
        let client = setup_logged_in_client(&mock_server).await;

        Mock::given(method("GET"))
            .and(path("/SaunaApp/GetData"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(fixture("sauna_status_sauna_mode.json")),
            )
            .mount(&mock_server)
            .await;

        // Mock the ChangeTemperature endpoint (configure now uses individual endpoints)
        Mock::given(method("POST"))
            .and(path("/SaunaApp/ChangeTemperature"))
            .and(body_string_contains("\"temperature\":85"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"success": true}"#))
            .mount(&mock_server)
            .await;

        let result = client
            .configure(
                "364cc9db-86f1-49d1-86cd-f6ef9b20a490",
                &SaunaSettings {
                    temperature: Some(85),
                    ..Default::default()
                },
            )
            .await;

        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_configure_with_time() {
        let mock_server = MockServer::start().await;
        let client = setup_logged_in_client(&mock_server).await;

        // Mock the SetSelectedTime endpoint
        Mock::given(method("POST"))
            .and(path("/SaunaApp/SetSelectedTime"))
            .and(body_string_contains("\"time_set\":true"))
            .and(body_string_contains("\"hours\":18"))
            .and(body_string_contains("\"minutes\":30"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"success": true}"#))
            .mount(&mock_server)
            .await;

        let result = client
            .configure(
                "364cc9db-86f1-49d1-86cd-f6ef9b20a490",
                &SaunaSettings {
                    start_time: Some((18, 30)),
                    ..Default::default()
                },
            )
            .await;

        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_configure_no_changes() {
        let client = KlafsClient::new().unwrap();

        // No parameters provided
        let result = client
            .configure(
                "364cc9db-86f1-49d1-86cd-f6ef9b20a490",
                &SaunaSettings::default(),
            )
            .await;
        assert!(matches!(result, Err(KlafsError::InvalidParameter { .. })));
    }
}

mod validation_tests {
    use super::*;

    #[tokio::test]
    async fn test_invalid_pin_format_too_short() {
        let client = KlafsClient::new().unwrap();
        let result = client
            .power_on("364cc9db-86f1-49d1-86cd-f6ef9b20a490", "123", None)
            .await;
        assert!(matches!(result, Err(KlafsError::InvalidParameter { .. })));
        if let Err(KlafsError::InvalidParameter { message }) = result {
            assert!(message.contains("4 digits"));
        }
    }

    #[tokio::test]
    async fn test_invalid_pin_format_too_long() {
        let client = KlafsClient::new().unwrap();
        let result = client
            .power_on("364cc9db-86f1-49d1-86cd-f6ef9b20a490", "12345", None)
            .await;
        assert!(matches!(result, Err(KlafsError::InvalidParameter { .. })));
    }

    #[tokio::test]
    async fn test_invalid_pin_format_non_numeric() {
        let client = KlafsClient::new().unwrap();
        let result = client
            .power_on("364cc9db-86f1-49d1-86cd-f6ef9b20a490", "abcd", None)
            .await;
        assert!(matches!(result, Err(KlafsError::InvalidParameter { .. })));
    }

    #[tokio::test]
    async fn test_invalid_sauna_id_format() {
        let client = KlafsClient::new().unwrap();

        // Test with garbage string
        let result = client.get_status("not-a-uuid").await;
        assert!(matches!(result, Err(KlafsError::InvalidParameter { .. })));
        if let Err(KlafsError::InvalidParameter { message }) = result {
            assert!(message.contains("Invalid sauna ID format"));
        }
    }

    #[tokio::test]
    async fn test_invalid_sauna_id_empty() {
        let client = KlafsClient::new().unwrap();
        let result = client.get_status("").await;
        assert!(matches!(result, Err(KlafsError::InvalidParameter { .. })));
    }

    #[tokio::test]
    async fn test_invalid_sauna_id_partial_uuid() {
        let client = KlafsClient::new().unwrap();
        let result = client.get_status("364cc9db-86f1-49d1").await;
        assert!(matches!(result, Err(KlafsError::InvalidParameter { .. })));
    }
}

mod debug_tests {
    use super::*;

    #[tokio::test]
    async fn test_debug_traffic_capture() {
        let mock_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/Account/Login"))
            .respond_with(ResponseTemplate::new(200).set_body_string(fixture("login_page.html")))
            .mount(&mock_server)
            .await;

        Mock::given(method("POST"))
            .and(path("/Account/Login"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(fixture("login_success.html"))
                    .insert_header("Set-Cookie", ".ASPXAUTH=test-auth-cookie; path=/"),
            )
            .mount(&mock_server)
            .await;

        let client = create_test_client(&mock_server);
        client
            .login("test@example.com", "password123")
            .await
            .unwrap();

        // Check that traffic was captured
        let traffic = client.debugger().get_traffic().await;
        assert!(
            traffic.len() >= 2,
            "Should have captured at least 2 requests"
        );

        // Verify first request (GET login page)
        assert_eq!(traffic[0].method, "GET");
        assert!(traffic[0].url.contains("/Account/Login"));

        // Verify second request (POST login)
        assert_eq!(traffic[1].method, "POST");
        assert!(traffic[1].url.contains("/Account/Login"));
    }
}

/// How the client handles what the real server does, as opposed to what one would expect
mod server_behaviour_tests {
    use super::*;

    const SAUNA_ID: &str = "364cc9db-86f1-49d1-86cd-f6ef9b20a490";

    async fn server_answering(verb: &str, body: impl Into<String>) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method(verb))
            .respond_with(ResponseTemplate::new(200).set_body_string(body.into()))
            .mount(&server)
            .await;
        server
    }

    async fn posted_paths(server: &MockServer) -> Vec<String> {
        let requests = server.received_requests().await.unwrap();
        requests
            .iter()
            .filter(|request| request.method.as_str() == "POST")
            .map(|request| request.url.path().to_string())
            .collect()
    }

    #[tokio::test]
    async fn power_off_fails_unless_the_server_confirms_it() {
        for body in [
            r#"{"Success":false,"ErrorMessage":"Sauna nicht erreichbar"}"#.to_string(),
            r#"{"LoginRequired":true}"#.to_string(),
            fixture("login_page.html"),
            "{}".to_string(),
            String::new(),
        ] {
            let server = server_answering("POST", body.clone()).await;
            let result = create_test_client(&server).power_off(SAUNA_ID).await;
            assert!(result.is_err(), "{body:?} must not count as switched off");
        }
    }

    #[tokio::test]
    async fn every_command_reports_an_expired_session() {
        let server = server_answering("POST", fixture("login_page.html")).await;
        let client = create_test_client(&server);

        for (command, result) in [
            ("power_on", client.power_on(SAUNA_ID, "1234", None).await),
            ("power_off", client.power_off(SAUNA_ID).await),
            ("mode", client.set_mode(SAUNA_ID, SaunaMode::Sauna).await),
            ("time", client.set_selected_time(SAUNA_ID, None).await),
            ("light", client.set_light(SAUNA_ID, true, None).await),
            ("sunset", client.set_sunset(SAUNA_ID, false, None).await),
        ] {
            assert!(
                matches!(result, Err(KlafsError::SessionExpired)),
                "{command}: {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn queries_report_an_expired_session() {
        for body in [
            r#"{"LoginRequired":true}"#.into(),
            fixture("login_page.html"),
        ] {
            let server = server_answering("GET", body).await;
            let result = create_test_client(&server).get_status(SAUNA_ID).await;
            assert!(matches!(result, Err(KlafsError::SessionExpired)));
        }

        let server = server_answering("GET", fixture("login_page.html")).await;
        let result = create_test_client(&server).list_saunas().await;
        assert!(matches!(result, Err(KlafsError::SessionExpired)));
    }

    #[tokio::test]
    async fn remote_start_without_safety_check_is_not_an_account_lock() {
        let body =
            r#"{"Success":false,"ErrorMessage":"Bitte Sicherheitskontrolle durchf&#252;hren"}"#;
        let server = server_answering("POST", body).await;
        let result = create_test_client(&server)
            .power_on(SAUNA_ID, "1234", None)
            .await;
        let Err(KlafsError::SafetyCheckRequired { message }) = result else {
            panic!("expected SafetyCheckRequired, got {result:?}");
        };
        assert_eq!(message, "Bitte Sicherheitskontrolle durchführen");
    }

    #[tokio::test]
    async fn status_tolerates_unknown_and_missing_values() {
        let body = fixture("sauna_status.json")
            .replace("\"opStatus\": 0", "\"opStatus\": 4")
            .replace("\"ErrorMessage\": \"\"", "\"ErrorMessage\": null")
            .replace("\"currentTemperature\": 22", "\"currentTemperature\": 141");
        let server = server_answering("GET", body).await;
        let status = create_test_client(&server)
            .get_status(SAUNA_ID)
            .await
            .unwrap();

        assert_eq!(status.op_status, OpStatus::Unknown(4));
        assert_eq!(status.cabin_temperature(), None);
        assert_eq!(serde_json::to_value(&status).unwrap()["opStatus"], 4);
    }

    #[tokio::test]
    async fn status_of_another_sauna_is_an_error() {
        let server = server_answering("GET", fixture("sauna_status.json")).await;
        let result = create_test_client(&server)
            .get_status("a1b2c3d4-e5f6-7890-abcd-ef1234567890")
            .await;
        assert!(matches!(result, Err(KlafsError::UnexpectedResponse { .. })));
    }

    #[tokio::test]
    async fn incomplete_sauna_list_is_an_error() {
        let page = fixture("saunas_list.html");
        let id_cell = r#"<label id="lblsaunaId">a1b2c3d4-e5f6-7890-abcd-ef1234567890</label>"#;
        let (first_row, second_row) = page.rsplit_once("iw-sauna-webgrid-row-style").unwrap();

        for (case, body) in [
            ("row without an ID", page.replace(id_cell, "")),
            (
                "row with another style",
                format!("{first_row}other-row-style{second_row}"),
            ),
        ] {
            assert_ne!(body, page);
            let server = server_answering("GET", body).await;
            let result = create_test_client(&server).list_saunas().await;
            assert!(
                matches!(result, Err(KlafsError::UnexpectedResponse { .. })),
                "{case}: {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn invalid_configuration_changes_nothing() {
        let settings = |mode, temperature, humidity_level| SaunaSettings {
            mode,
            temperature: Some(temperature),
            humidity_level,
            start_time: None,
        };
        for (status, settings) in [
            ("sauna_status_sauna_mode.json", settings(None, 85, Some(5))),
            ("sauna_status.json", settings(None, 85, None)),
            (
                "sauna_status_sauna_mode.json",
                settings(Some(SaunaMode::Sanarium), 85, None),
            ),
        ] {
            let server = server_answering("GET", fixture(status)).await;
            let result = create_test_client(&server)
                .configure(SAUNA_ID, &settings)
                .await;
            assert!(matches!(result, Err(KlafsError::InvalidParameter { .. })));
            assert!(posted_paths(&server).await.is_empty(), "{settings:?}");
        }
    }

    #[tokio::test]
    async fn configuration_sets_the_mode_first_and_stops_at_a_failure() {
        let settings = SaunaSettings {
            mode: Some(SaunaMode::Sanarium),
            temperature: Some(60),
            humidity_level: Some(5),
            start_time: None,
        };

        let server = server_answering("POST", fixture("power_success.json")).await;
        let client = create_test_client(&server);
        client.configure(SAUNA_ID, &settings).await.unwrap();
        assert_eq!(
            posted_paths(&server).await,
            [
                "/SaunaApp/SetMode",
                "/SaunaApp/ChangeTemperature",
                "/SaunaApp/ChangeHumLevel"
            ]
        );

        let server = server_answering("POST", r#"{"Success":false}"#).await;
        let client = create_test_client(&server);
        assert!(client.configure(SAUNA_ID, &settings).await.is_err());
        assert_eq!(posted_paths(&server).await, ["/SaunaApp/SetMode"]);
    }

    /// Server that accepts the first login and answers later ones with `second`
    async fn server_with_second_login(second: ResponseTemplate) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string(fixture("login_page.html")))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(fixture("login_success.html"))
                    .insert_header("Set-Cookie", ".ASPXAUTH=first; path=/"),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(second)
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn cookie_from_an_earlier_login_does_not_count() {
        let server = server_with_second_login(ResponseTemplate::new(200)).await;
        let client = create_test_client(&server);
        client.login("first", "password").await.unwrap();
        let result = client.login("second", "password").await;
        assert!(matches!(
            result,
            Err(KlafsError::AuthenticationFailed { .. })
        ));
    }

    #[tokio::test]
    async fn anonymous_cookie_is_not_a_login() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(fixture("login_page.html"))
                    .insert_header("Set-Cookie", "ASP.NET_SessionId=anonymous; path=/"),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string(fixture("login_failed.html")))
            .mount(&server)
            .await;

        let client = create_test_client(&server);
        let result = client.login("user", "wrong").await;
        let Err(KlafsError::AuthenticationFailed { message }) = result else {
            panic!("expected AuthenticationFailed, got {result:?}");
        };
        assert_eq!(message, "Benutzername oder Passwort ist ungültig.");
        assert!(!client.is_logged_in());
    }

    #[test]
    fn invalid_base_url_is_an_error() {
        let result = KlafsClient::with_config(ClientConfig::for_testing("not a url"));
        assert!(matches!(result, Err(KlafsError::InvalidParameter { .. })));
    }

    fn log_file(name: &str) -> std::path::PathBuf {
        let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        let _ = std::fs::remove_file(&path);
        path
    }

    #[tokio::test]
    async fn nothing_is_recorded_while_debugging_is_disabled() {
        let server = server_answering("GET", fixture("sauna_status.json")).await;
        let path = log_file("disabled.log");
        let client = KlafsClient::with_config(ClientConfig {
            base_url: server.uri(),
            debug: DebugConfig::default().with_log_file(path.clone()),
            timeout_secs: 5,
        })
        .unwrap();
        client.disable_debug();
        client.get_status(SAUNA_ID).await.unwrap();

        assert!(client.debugger().get_traffic().await.is_empty());
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn log_file_is_private_and_holds_no_secrets() {
        let server = server_with_second_login(ResponseTemplate::new(500)).await;
        let path = log_file("secrets.log");
        let client = KlafsClient::with_config(ClientConfig {
            base_url: server.uri(),
            debug: DebugConfig::enabled().with_log_file(path.clone()),
            timeout_secs: 5,
        })
        .unwrap();
        client.login("user", "my-password").await.unwrap();
        let _ = client.power_on(SAUNA_ID, "9876", None).await;

        let log = std::fs::read_to_string(&path).unwrap();
        assert!(log.contains("/SaunaApp/StartCabin"));
        for secret in [
            "my-password",
            "9876",
            "ASPXAUTH=first",
            "test-csrf-token-12345",
            "new-csrf-token-67890",
        ] {
            assert!(!log.contains(secret), "{secret} is in the log:\n{log}");
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[tokio::test]
    async fn network_errors_are_written_to_the_log_file() {
        let path = log_file("network.log");
        let client = KlafsClient::with_config(ClientConfig {
            // Nothing listens on this port
            base_url: "http://127.0.0.1:1".to_string(),
            debug: DebugConfig::enabled().with_log_file(path.clone()),
            timeout_secs: 5,
        })
        .unwrap();

        assert!(client.get_status(SAUNA_ID).await.is_err());
        let traffic = client.debugger().get_traffic().await;
        assert!(traffic[0].error.is_some());
        assert!(path.exists());
    }
}
