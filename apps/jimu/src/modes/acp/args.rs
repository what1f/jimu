use crate::session::HostConfig;
use std::collections::HashMap;
pub(crate) fn auth_env(config: &HostConfig) -> HashMap<String, String> {
    HashMap::from([(
        "JIMU_HOME".into(),
        config.jimu_home.to_string_lossy().into_owned(),
    )])
}
