//! Stable service bindings shared by local and paired-node command execution.

use crate::{ids::validate_alias, network::http_service::parse_address, ServiceId};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    net::{Ipv4Addr, SocketAddrV4},
};

/// Shell names mapped to registered service IDs. Tool input uses the public
/// service address; the authenticated execution protocol carries only IDs.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CommandServices(BTreeMap<String, ServiceId>);

impl CommandServices {
    pub fn from_tool(requested: Option<&Value>) -> io::Result<Self> {
        let Some(requested) = requested else {
            return Ok(Self::default());
        };
        let values = requested
            .as_object()
            .ok_or_else(|| invalid("Map command environment names to tofu://service addresses."))?;
        let bindings = values
            .iter()
            .map(|(name, address)| {
                let service = address.as_str().and_then(parse_address).ok_or_else(|| {
                    invalid(format!("Provide a tofu://service address for {name}."))
                })?;
                Ok((name.clone(), service))
            })
            .collect::<io::Result<_>>()?;
        let bindings = Self(bindings);
        bindings.validate()?;
        Ok(bindings)
    }

    pub fn validate(&self) -> io::Result<()> {
        for (name, service) in &self.0 {
            let mut characters = name.bytes();
            let valid_name = characters
                .next()
                .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == b'_')
                && characters.all(|ch| ch.is_ascii_alphanumeric() || ch == b'_');
            if !valid_name {
                return Err(invalid(format!(
                    "Use a valid shell environment name for the service binding {name:?}."
                )));
            }
            validate_alias(service.as_str()).map_err(|error| invalid(error.to_string()))?;
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn addresses(&self) -> BTreeMap<&str, String> {
        self.0
            .iter()
            .map(|(name, service)| {
                (
                    name.as_str(),
                    crate::network::http_service::address(service),
                )
            })
            .collect()
    }

    pub fn service_ids(&self) -> BTreeSet<ServiceId> {
        self.0.values().cloned().collect()
    }

    pub fn add_environment(
        &self,
        environment: &mut BTreeMap<String, String>,
        ports: &BTreeMap<ServiceId, u16>,
    ) -> io::Result<()> {
        for (name, service) in &self.0 {
            if environment.contains_key(name) {
                return Err(invalid(format!(
                    "Use a distinct shell environment name for the service binding {name:?}."
                )));
            }
            let port = ports
                .get(service)
                .filter(|port| **port != 0)
                .ok_or_else(|| invalid("A command service has no loopback port."))?;
            let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, *port).to_string();
            environment.insert(name.clone(), address);
        }
        Ok(())
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}
