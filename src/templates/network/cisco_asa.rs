use super::cisco::cisco_with_paging;
use crate::device::{DeviceHandler, DeviceHandlerConfig};
use crate::error::ConnectError;

pub fn cisco_asa_config() -> DeviceHandlerConfig {
    cisco_with_paging("terminal pager 0", r"\s*<--- More --->\s*")
}

pub fn cisco_asa() -> Result<DeviceHandler, ConnectError> {
    cisco_asa_config().build()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cisco_asa_recognizes_its_own_pager() {
        let handler = cisco_asa().unwrap();
        assert!(handler.read_more("<--- More --->"));
        assert!(!handler.read_more("--More--"));
    }
}
