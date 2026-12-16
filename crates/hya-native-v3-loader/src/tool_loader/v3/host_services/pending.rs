use super::*;

fn to_v3_interaction(i: abi::PendingInteraction) -> h::PendingInteraction {
    use h::pending_interaction::Kind;
    let kind = match i.kind {
        abi::InteractionKind::Question(q) => Kind::Question(h::PendingQuestion {
            questions_json: q.to_string(),
        }),
        abi::InteractionKind::Permission {
            action,
            resource,
            always,
            tool,
            follower_count,
            group,
        } => {
            let (tool, tool_input_json) =
                tool.map(|(name, input)| (name, input.to_string())).unzip();
            Kind::Permission(h::PendingPermission {
                action,
                resource,
                always,
                tool,
                follower_count,
                group_json: group.map(|v| v.to_string()),
                tool_input_json,
            })
        }
    };
    h::PendingInteraction {
        id: i.id,
        session: i.session.to_string(),
        kind: Some(kind),
    }
}
fn from_v3_response(r: h::RespondInteractionRequest) -> abi::InteractionResponse {
    use h::respond_interaction_request::Reply;
    let reply = r.reply.map(|x| match x {
        Reply::Question(q) => abi::InteractionReply::Question {
            answers: q.answers.into_iter().map(|a| a.labels).collect(),
            rejected: q.rejected,
        },
        Reply::Permission(p) => abi::InteractionReply::Permission {
            choice: match w::PermissionDecision::try_from(p.decision) {
                Ok(w::PermissionDecision::AllowOnce) => abi::PermissionChoice::Once,
                Ok(w::PermissionDecision::AllowAlways) => abi::PermissionChoice::Always,
                Ok(w::PermissionDecision::Reject) => abi::PermissionChoice::Reject,
                _ => abi::PermissionChoice::Invalid,
            },
            feedback: p.feedback,
        },
    });
    abi::InteractionResponse { id: r.id, reply }
}
rpc_impl! { interactions for Interactions {
    list_interactions(self, _c, r: h::ListInteractionsRequest) -> h::ListInteractionsResponse => {
        ok(h::ListInteractionsResponse { interactions: self.interactions.list_interactions(&self.bundle, r.message.session.as_deref().map(parse).transpose()?).await.he()?.into_iter().map(to_v3_interaction).collect() })
    },
    respond_interaction(self, _c, r: h::RespondInteractionRequest) -> w::Empty => {
        self.interactions.respond_interaction(&self.bundle, from_v3_response(r.message)).await.he()?;
        Ok(Packet::default())
    },
}}
