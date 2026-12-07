//! Stable service bindings shared by local and paired-node command execution.

use crate::{
    ids::validate_alias,
    network::{
        evaluate_export_permission,
        http_service::{self, HttpService},
        public_page::PublicPage,
        tcp_service::TcpService,
        DataClassification, NetworkServiceExport,
    },
    NodeId, ServiceId,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    net::{Ipv4Addr, SocketAddrV4},
};

/// A bare ID is unresolved on input and TCP after Home admission. The full
/// logical address on the private node wire identifies a resolved HTTP binding.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
enum Binding {
    Tcp(ServiceId),
    Http(ServiceId),
    Web(PublicPage),
}

impl TryFrom<String> for Binding {
    type Error = String;

    fn try_from(address: String) -> Result<Self, Self::Error> {
        if let Some(page) = PublicPage::parse(&address) {
            return Ok(Self::Web(page));
        }
        if let Some(id) = http_service::parse_address(&address) {
            return Ok(Self::Http(id));
        }
        validate_alias(&address).map_err(|error| error.to_string())?;
        ServiceId::parse(address)
            .map(Self::Tcp)
            .map_err(|error| error.to_string())
    }
}

impl From<Binding> for String {
    fn from(binding: Binding) -> Self {
        match binding {
            Binding::Tcp(service) => service.to_string(),
            Binding::Http(service) => http_service::address(&service),
            Binding::Web(page) => page.target().to_owned(),
        }
    }
}

/// Environment names for approved command-local addresses.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CommandServices(BTreeMap<String, Binding>);

impl CommandServices {
    pub fn from_tool(requested: Option<&Value>) -> io::Result<Self> {
        let Some(requested) = requested else {
            return Ok(Self::default());
        };
        let values = requested.as_object().ok_or_else(|| {
            invalid(
                "Map command environment names to tofu://service addresses or public HTTP(S) URLs.",
            )
        })?;
        let bindings = values
            .iter()
            .map(|(name, address)| {
                let service = address.as_str().and_then(|address| {
                    http_service::parse_address(address).map(Binding::Tcp)
                        .or_else(|| PublicPage::parse(address).map(Binding::Web))
                }).ok_or_else(|| invalid(format!(
                    "Provide a tofu://service address or a public HTTP(S) URL without credentials, a query or fragment for {name}."
                )))?;
                Ok((name.clone(), service))
            })
            .collect::<io::Result<_>>()?;
        let bindings = Self(bindings);
        bindings.validate()?;
        Ok(bindings)
    }

    pub fn validate(&self) -> io::Result<()> {
        for name in self.0.keys() {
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
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn validate_request(&self) -> io::Result<()> {
        self.validate()?;
        if self.named_http().next().is_some() {
            return Err(invalid(
                "Home selects the protocol for named command services.",
            ));
        }
        Ok(())
    }

    pub fn resolve_http(&mut self, ids: &BTreeSet<ServiceId>) -> io::Result<()> {
        if !ids.is_subset(&self.service_ids()) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        for binding in self.0.values_mut() {
            if let Binding::Tcp(id) = binding {
                if ids.contains(id) {
                    *binding = Binding::Http(id.clone());
                }
            }
        }
        Ok(())
    }

    pub fn approved_http(
        ids: &BTreeSet<ServiceId>,
        exports: &[NetworkServiceExport],
        home: &NodeId,
        consumer: &NodeId,
        now: f64,
    ) -> io::Result<BTreeSet<ServiceId>> {
        let (http, tcp) = Self::approved_named_protocols(ids, exports, home, consumer, now)?;
        if let Some(id) = ids
            .iter()
            .find(|id| !tcp.contains(*id) && !http.contains(*id))
        {
            return Err(Self::missing_approval(id, home, consumer));
        }
        Ok(http)
    }

    /// Classify existing approvals without interpreting a missing grant as TCP.
    pub fn approved_named_protocols(
        ids: &BTreeSet<ServiceId>,
        exports: &[NetworkServiceExport],
        home: &NodeId,
        consumer: &NodeId,
        now: f64,
    ) -> io::Result<(BTreeSet<ServiceId>, BTreeSet<ServiceId>)> {
        let mut http = BTreeSet::new();
        let mut tcp = BTreeSet::new();
        for export in exports {
            let protocol = HttpService::from_export(export)
                .map(|service| (service.id().clone(), false))
                .or_else(|| {
                    TcpService::from_export(export).map(|service| (service.id().clone(), true))
                });
            let Some((id, duplex)) = protocol else {
                continue;
            };
            if !ids.contains(&id)
                || !export.data_policy.allowed_environments.is_empty()
                || !export
                    .data_policy
                    .permits(DataClassification::Internal, duplex)
                || !evaluate_export_permission(export, home, consumer, None, None, &[], now)
                    .0
                    .effective
            {
                continue;
            }
            if duplex {
                tcp.insert(id);
            } else {
                http.insert(id);
            }
        }
        if let Some(id) = http.intersection(&tcp).next() {
            return Err(invalid(format!(
                "{} has both HTTP and TCP approval for this command. Give the services distinct IDs.",
                http_service::address(id),
            )));
        }
        Ok((http, tcp))
    }

    pub fn missing_approval(id: &ServiceId, home: &NodeId, consumer: &NodeId) -> io::Error {
        let audience = if consumer == home {
            "Home commands".into()
        } else {
            format!("commands on node {consumer}")
        };
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "Service {} is not approved for {audience}.",
                http_service::address(id),
            ),
        )
    }

    pub fn addresses(&self) -> BTreeMap<&str, String> {
        self.0
            .iter()
            .map(|(name, binding)| {
                (
                    name.as_str(),
                    match binding {
                        Binding::Tcp(service) | Binding::Http(service) => {
                            http_service::address(service)
                        }
                        Binding::Web(page) => page.target().to_owned(),
                    },
                )
            })
            .collect()
    }

    pub fn service_ids(&self) -> BTreeSet<ServiceId> {
        self.0
            .values()
            .filter_map(|binding| match binding {
                Binding::Tcp(service) => Some(service.clone()),
                Binding::Http(_) | Binding::Web(_) => None,
            })
            .collect()
    }

    pub fn web(&self) -> impl Iterator<Item = (&str, &PublicPage)> {
        self.0.iter().filter_map(|(name, binding)| match binding {
            Binding::Tcp(_) | Binding::Http(_) => None,
            Binding::Web(page) => Some((name.as_str(), page)),
        })
    }

    pub fn named_http(&self) -> impl Iterator<Item = (&str, &ServiceId)> {
        self.0.iter().filter_map(|(name, binding)| match binding {
            Binding::Http(id) => Some((name.as_str(), id)),
            Binding::Tcp(_) | Binding::Web(_) => None,
        })
    }

    pub fn check_environment(&self, environment: &BTreeMap<String, String>) -> io::Result<()> {
        if let Some(name) = self.0.keys().find(|name| environment.contains_key(*name)) {
            return Err(invalid(format!(
                "Use a distinct shell environment name for the service binding {name:?}."
            )));
        }
        Ok(())
    }

    pub fn add_environment(
        &self,
        environment: &mut BTreeMap<String, String>,
        ports: &BTreeMap<ServiceId, u16>,
    ) -> io::Result<()> {
        self.check_environment(environment)?;
        for (name, binding) in &self.0 {
            let Binding::Tcp(service) = binding else {
                continue;
            };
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_web_binding_round_trips_without_changing_the_legacy_tcp_wire() {
        let input = json!({
            "DB":"tofu://service/db",
            "DATA_URL":"HTTPS://DATA.EXAMPLE:443/data.bin",
        });
        let services = CommandServices::from_tool(Some(&input)).unwrap();
        let wire = json!({"DB":"db", "DATA_URL":"https://data.example/data.bin"});
        assert_eq!(serde_json::to_value(&services).unwrap(), wire);
        let services: CommandServices = serde_json::from_value(wire).unwrap();
        assert_eq!(
            serde_json::to_value(services.addresses()).unwrap(),
            json!({"DB":"tofu://service/db", "DATA_URL":"https://data.example/data.bin"})
        );
        assert_eq!(
            services.service_ids(),
            BTreeSet::from([ServiceId::parse("db").unwrap()])
        );
        assert_eq!(services.web().next().unwrap().0, "DATA_URL");
        for url in ["https://data.example/?key=private", "http://127.0.0.1/file"] {
            assert!(CommandServices::from_tool(Some(&json!({"URL":url}))).is_err());
            assert!(serde_json::from_value::<CommandServices>(json!({"URL":url})).is_err());
        }
    }

    #[test]
    fn named_protocol_is_decided_by_approval_for_the_consumer() {
        use crate::changes::{share_http_service, share_tcp_service};
        use crate::network::tcp_service::Audience;

        let id = ServiceId::parse("builds").unwrap();
        let home = NodeId::parse("home").unwrap();
        let peer = NodeId::parse("peer").unwrap();
        let provider = NodeId::parse("provider").unwrap();
        let http = HttpService::parse(&id, "http://localhost:3000/exports").unwrap();
        let tcp = TcpService::parse(&id, "tcp://localhost:5432").unwrap();
        let config =
            share_http_service(Default::default(), &http, &home, [provider.clone()], true).unwrap();
        let config =
            share_tcp_service(config, &tcp, &home, [provider], Audience::HomeCommands).unwrap();
        let exports = crate::registered::config_list(&config, "network_exports").unwrap();
        let input = json!({"EXPORT_URL":"tofu://service/builds", "ALIAS":"tofu://service/builds"});
        let mut services = CommandServices::from_tool(Some(&input)).unwrap();
        let ids = services.service_ids();
        assert!(
            CommandServices::approved_http(&ids, &exports, &home, &home, 1.0)
                .unwrap_err()
                .to_string()
                .contains("both HTTP and TCP approval")
        );
        let resolved = CommandServices::approved_http(&ids, &exports, &home, &peer, 1.0).unwrap();
        assert_eq!(resolved, ids);
        services.resolve_http(&resolved).unwrap();
        assert!(services.service_ids().is_empty());
        assert_eq!(serde_json::to_value(&services).unwrap(), input);
        assert_eq!(serde_json::to_value(services.addresses()).unwrap(), input);
        assert!(services.validate_request().is_err());
        let decoded: CommandServices = serde_json::from_value(input).unwrap();
        assert_eq!(decoded.named_http().count(), 2);
        assert!(decoded.validate().is_ok());
    }
}
