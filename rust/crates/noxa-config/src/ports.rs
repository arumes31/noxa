//! Product-owned network ports and default listen addresses (`internal/config/ports.go`).

pub const DEFAULT_CONTROL_PORT: u16 = 12333;
pub const DEFAULT_UDP_PORT: u16 = 12334;
pub const DEFAULT_QUERY_PORT: u16 = 12335;
pub const DEFAULT_FILE_PORT: u16 = 12336;
pub const DEFAULT_HEALTH_PORT: u16 = 12337;
pub const DEFAULT_GRPC_PORT: u16 = 12338;
pub const DEFAULT_QUERY_SSH_PORT: u16 = 12339;
pub const DEFAULT_TURN_PORT: u16 = 12340;
pub const DEFAULT_TURN_TLS_PORT: u16 = 12341;
pub const DEFAULT_TURN_RELAY_MIN: u16 = 12342;
/// Bundled coturn pool; managed TURN defaults to 12597 in `Config::default()`.
pub const DEFAULT_TURN_RELAY_MAX: u16 = 12366;

pub const DEFAULT_TCP_ADDR: &str = ":12333";
pub const DEFAULT_UDP_ADDR: &str = ":12334";
pub const DEFAULT_QUERY_ADDR: &str = "127.0.0.1:12335";
pub const DEFAULT_FILE_ADDR: &str = ":12336";
pub const DEFAULT_HEALTH_ADDR: &str = "127.0.0.1:12337";
pub const DEFAULT_GRPC_ADDR: &str = "127.0.0.1:12338";
pub const DEFAULT_QUERY_SSH_ADDR: &str = ":12339";
