use crate::{
    app_state::AppState, managed_agents::RelayAgentInfo, nostr_convert, relay::query_relay,
};

const RELAY_DIRECTORY_PAGE_SIZE: usize = 500;
const PROFILE_AUTHOR_CHUNK_SIZE: usize = 250;

fn advance_relay_cursor(
    filter: &mut serde_json::Value,
    page: &[nostr::Event],
) -> Result<(), String> {
    let last = page
        .last()
        .expect("a full relay page always has a last event");
    let next_until = last.created_at.as_secs();
    let next_before_id = last.id.to_hex();
    if filter.get("until").and_then(serde_json::Value::as_u64) == Some(next_until)
        && filter.get("before_id").and_then(serde_json::Value::as_str)
            == Some(next_before_id.as_str())
    {
        return Err("relay directory pagination made no progress".to_string());
    }
    filter["until"] = serde_json::json!(next_until);
    filter["before_id"] = serde_json::json!(next_before_id);
    Ok(())
}

async fn query_all_relay_pages(
    state: &AppState,
    mut filter: serde_json::Value,
) -> Result<Vec<nostr::Event>, String> {
    filter["limit"] = serde_json::json!(RELAY_DIRECTORY_PAGE_SIZE);
    let mut events = Vec::new();
    loop {
        let page = query_relay(state, &[filter.clone()]).await?;
        let done = page.len() < RELAY_DIRECTORY_PAGE_SIZE;
        if !done {
            advance_relay_cursor(&mut filter, &page)?;
        }
        events.extend(page);
        if done {
            return Ok(events);
        }
    }
}

pub(super) async fn list_relay_agents(state: &AppState) -> Result<Vec<RelayAgentInfo>, String> {
    let directory_result =
        query_all_relay_pages(state, serde_json::json!({"kinds": [10100]})).await;
    let managed_result = query_all_relay_pages(state, serde_json::json!({"kinds": [30177]})).await;
    let (directory_events, managed_agent_events) = match (directory_result, managed_result) {
        (Ok(directory), Ok(managed)) => (directory, managed),
        (_, Err(error)) => return Err(format!("relay agent managed-policy query failed: {error}")),
        (Err(error), Ok(managed)) => {
            tracing::warn!("relay agent runtime-directory query failed: {error}");
            (Vec::new(), managed)
        }
    };

    let agent_pubkeys =
        nostr_convert::agent_directory::managed_agent_pubkeys_from_events(&managed_agent_events);
    let agent_pubkeys: Vec<_> = agent_pubkeys.into_iter().collect();
    let mut profile_events = Vec::new();
    for authors in agent_pubkeys.chunks(PROFILE_AUTHOR_CHUNK_SIZE) {
        match query_relay(
            state,
            &[serde_json::json!({
                "authors": authors,
                "kinds": [0],
                "limit": PROFILE_AUTHOR_CHUNK_SIZE,
            })],
        )
        .await
        {
            Ok(mut profiles) => profile_events.append(&mut profiles),
            Err(error) => {
                return Err(format!("relay agent owner-profile query failed: {error}"));
            }
        }
    }
    let mut agents = nostr_convert::agent_directory::relay_agents_from_directory_events(
        &directory_events,
        &managed_agent_events,
        &profile_events,
    );
    if agents.is_empty() {
        return Ok(agents);
    }

    let verified_agent_pubkeys: std::collections::HashSet<String> =
        agents.iter().map(|agent| agent.pubkey.clone()).collect();
    let relay_pubkey = match super::super::identity_archive::fetch_relay_self(state).await {
        Ok(Some(pubkey)) => pubkey,
        Ok(None) => return Ok(agents),
        Err(error) => {
            tracing::warn!("relay agent membership authority lookup failed: {error}");
            return Ok(agents);
        }
    };
    let membership_events = match query_all_relay_pages(
        state,
        serde_json::json!({
            "kinds": [39002],
            "authors": [relay_pubkey.clone()],
        }),
    )
    .await
    {
        Ok(events) => events,
        Err(error) => {
            tracing::warn!("relay agent channel-membership enrichment failed: {error}");
            return Ok(agents);
        }
    };
    let channel_ids = nostr_convert::agent_directory::agent_channel_ids_from_member_events(
        &membership_events,
        &verified_agent_pubkeys,
        &relay_pubkey,
    );
    for agent in &mut agents {
        agent.channel_ids = channel_ids.get(&agent.pubkey).cloned().unwrap_or_default();
    }

    Ok(agents)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Timestamp};

    #[test]
    fn relay_directory_cursor_uses_timestamp_and_event_id() {
        let event = EventBuilder::new(Kind::Custom(30177), "{}")
            .custom_created_at(Timestamp::from(42))
            .sign_with_keys(&Keys::generate())
            .expect("sign cursor event");
        let mut filter = serde_json::json!({"kinds": [30177]});

        advance_relay_cursor(&mut filter, std::slice::from_ref(&event))
            .expect("first cursor must advance");

        assert_eq!(filter["until"], 42);
        assert_eq!(filter["before_id"], event.id.to_hex());
    }

    #[test]
    fn relay_directory_cursor_rejects_a_repeated_page() {
        let event = EventBuilder::new(Kind::Custom(30177), "{}")
            .custom_created_at(Timestamp::from(42))
            .sign_with_keys(&Keys::generate())
            .expect("sign cursor event");
        let mut filter = serde_json::json!({"kinds": [30177]});

        advance_relay_cursor(&mut filter, std::slice::from_ref(&event))
            .expect("first cursor must advance");
        let error = advance_relay_cursor(&mut filter, std::slice::from_ref(&event))
            .expect_err("a repeated page must stop pagination");

        assert_eq!(error, "relay directory pagination made no progress");
    }
}
