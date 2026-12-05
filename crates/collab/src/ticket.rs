use std::{fmt, str::FromStr};

use iroh_base::EndpointAddr;
use iroh_tickets::{ParseError, Ticket};
use serde::{Deserialize, Serialize};

/// `session…` ticket: gossip topic + bootstrap peers. Fits in a URL fragment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTicket {
    pub topic: [u8; 32],
    pub peers: Vec<EndpointAddr>,
}

#[derive(Serialize, Deserialize)]
enum Wire {
    V1(SessionTicket),
}

impl Ticket for SessionTicket {
    const KIND: &'static str = "session";

    fn encode_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(&Wire::V1(self.clone())).expect("serializable")
    }

    fn decode_bytes(bytes: &[u8]) -> Result<Self, ParseError> {
        let Wire::V1(t) = postcard::from_bytes(bytes)?;
        Ok(t)
    }
}

impl FromStr for SessionTicket {
    type Err = ParseError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ticket::decode_string(s.trim().trim_start_matches('#'))
    }
}

impl fmt::Display for SessionTicket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&Ticket::encode_string(self))
    }
}
