//! The status of an environment without core: what it showed before it slept, with no one online, or a placeholder.

use std::io;

use crate::Sleeping;

const SLEEPING: &str = "This server is sleeping. Join to wake it up.";
const STARTING: &str = "This server is starting.";

/// The status packet `sleeping` answers pings with.
pub(super) fn status(sleeping: &Sleeping) -> io::Result<Vec<u8>> {
    let reported = sleeping.status.as_deref().and_then(crate::reports::asleep);
    let json = match reported {
        Some(json) => json,
        None => super::status_json(if sleeping.asleep { SLEEPING } else { STARTING }, 0, 0, None)?,
    };
    super::encode_status(json)
}

#[cfg(test)]
mod tests {
    use chunk_protocol::{Decode, VarInt, decode_packet, versions::v26_4::StatusResponse};
    use serde_json::{Value, json};

    use super::*;

    fn answered(sleeping: &Sleeping) -> Value {
        let packet = status(sleeping).unwrap();
        let mut frame = &packet[..];
        VarInt::decode(&mut frame).unwrap();
        let response = decode_packet::<StatusResponse>(frame).unwrap();
        serde_json::from_str(response.json.as_str()).unwrap()
    }

    #[test]
    fn answers_with_the_reported_status_and_no_one_online_or_a_placeholder() {
        let reported = json!({
            "version": { "name": "1.21", "protocol": 779 },
            "players": { "max": 20, "online": 3, "sample": [{ "name": "Alex", "id": "0" }] },
            "description": { "text": "Lobby" },
        });
        let sleeping = Sleeping {
            asleep: true,
            wake_on_ping: false,
            status: Some(reported.to_string().into()),
            ..Sleeping::default()
        };
        let shown = answered(&sleeping);
        assert_eq!(shown["players"], json!({ "max": 20, "online": 0 }));
        assert_eq!(shown["description"], reported["description"]);

        let unreported = answered(&Sleeping { asleep: true, ..Sleeping::default() });
        assert_eq!(unreported["description"]["text"], SLEEPING);
        assert_eq!(answered(&Sleeping::default())["description"]["text"], STARTING);
    }
}
