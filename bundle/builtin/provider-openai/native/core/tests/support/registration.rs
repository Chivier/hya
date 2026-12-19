use hya_bus::{
    BundleAuthor,
    wire::{handshake::registration::Descriptor, provider},
};

pub fn protocols<B: BundleAuthor>() -> Vec<provider::ProtocolRegistration> {
    B::new()
        .describe()
        .registrations
        .into_iter()
        .filter_map(|registration| match registration.descriptor {
            Some(Descriptor::Protocol(protocol)) => Some(protocol),
            _ => None,
        })
        .collect()
}

pub fn oauth<B: BundleAuthor>() -> Vec<provider::OAuthRegistration> {
    B::new()
        .describe()
        .registrations
        .into_iter()
        .filter_map(|registration| match registration.descriptor {
            Some(Descriptor::Oauth(oauth)) => Some(oauth),
            _ => None,
        })
        .collect()
}
