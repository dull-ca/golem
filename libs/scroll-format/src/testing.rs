use crate::{
    to_bytes, Chunk, Contents, Entry, Glyph, HostValue, Manifest, Perms, Policy, Scroll, Secret,
    TagSource, Text,
};

pub fn service(unit: &str) -> Glyph {
    Glyph::SystemdService { unit: unit.into() }
}

pub fn apt(name: &str) -> Glyph {
    Glyph::AptPackage { name: name.into() }
}

pub fn perms() -> Perms {
    Perms {
        mode: 0o644,
        owner: None,
        group: None,
    }
}

pub fn file(path: &str, contents: impl Into<Text>) -> Glyph {
    Glyph::Filesystem {
        path: path.into(),
        entry: Entry::File {
            contents: contents.into(),
            perms: perms(),
        },
    }
}

pub fn directory(path: &str) -> Glyph {
    Glyph::Filesystem {
        path: path.into(),
        entry: Entry::Directory {
            perms: Perms {
                mode: 0o755,
                ..perms()
            },
        },
    }
}

pub const FLEET_KEY: &str = "00112233445566778899aabbccddeeff\
                             00112233445566778899aabbccddeeff\
                             ffeeddccbbaa99887766554433221100\
                             ffeeddccbbaa99887766554433221100";

pub const OTHER_FLEET_KEY: &str = "ffeeddccbbaa99887766554433221100\
                                   ffeeddccbbaa99887766554433221100\
                                   00112233445566778899aabbccddeeff\
                                   00112233445566778899aabbccddeeff";

#[cfg(feature = "secrets")]
pub fn sealed(plaintext: &str) -> crate::Secret {
    crate::FleetKey::from_hex(FLEET_KEY)
        .unwrap()
        .seal(plaintext.as_bytes())
        .unwrap()
}

pub fn image_tag(image: &str, range: &str) -> Chunk {
    image_tag_from(image, range, TagSource::Registry)
}

pub fn pushed_image_tag(image: &str, range: &str, hook: &str) -> Chunk {
    image_tag_from(image, range, pushed_with_placeholder_token(hook))
}

pub fn pushed_with_placeholder_token(hook: &str) -> TagSource {
    let placeholder_token = Secret::Sealed {
        key_id: "fleet-2026".into(),
        ciphertext: vec![1, 2, 3],
    };
    pushed_by(hook, placeholder_token)
}

pub fn pushed_by(hook: &str, token: Secret) -> TagSource {
    TagSource::Pushed {
        hook: hook.into(),
        token,
    }
}

pub fn image_tag_from(image: &str, range: &str, source: TagSource) -> Chunk {
    Chunk::Resolve(HostValue::ImageTag {
        image: image.into(),
        range: range.into(),
        source,
    })
}

pub fn user_id(name: &str) -> Chunk {
    Chunk::Resolve(HostValue::UserId { name: name.into() })
}

pub fn group_id(name: &str) -> Chunk {
    Chunk::Resolve(HostValue::GroupId { name: name.into() })
}

pub fn image_line(image: &str, range: &str) -> Text {
    image_line_from(image, range, TagSource::Registry)
}

pub fn image_line_from(image: &str, range: &str, source: TagSource) -> Text {
    Text::composed(vec![
        Chunk::Lit(format!("Image={image}:")),
        image_tag_from(image, range, source),
    ])
}

pub fn quadlet(path: &str, image: &str, range: &str) -> Glyph {
    quadlet_from(path, image, range, TagSource::Registry)
}

pub fn quadlet_from(path: &str, image: &str, range: &str, source: TagSource) -> Glyph {
    file(path, image_line_from(image, range, source))
}

pub fn quadlet_path(name: &str) -> String {
    format!("/etc/containers/systemd/{name}.container")
}

pub fn container_unit(name: &str, image: &str, range: &str) -> Scroll {
    container_unit_from(name, image, range, TagSource::Registry)
}

pub fn container_unit_from(name: &str, image: &str, range: &str, source: TagSource) -> Scroll {
    leaf(
        name,
        vec![
            quadlet_from(&quadlet_path(name), image, range, source),
            service(&format!("{name}.service")),
        ],
    )
}

pub fn pin_line(name: &str, value: Chunk) -> Glyph {
    Glyph::LineInFile {
        path: "/etc/golem/pins".into(),
        line: Text::composed(vec![Chunk::Lit(format!("{name}=")), value]),
    }
}

pub fn leaf(name: &str, glyphs: Vec<Glyph>) -> Scroll {
    Scroll {
        name: name.into(),
        policy: None,
        notifies: vec![],
        poll_secs: None,
        contents: Contents::Glyphs(glyphs),
    }
}

pub fn branch(name: &str, children: Vec<Scroll>) -> Scroll {
    Scroll {
        name: name.into(),
        policy: None,
        notifies: vec![],
        poll_secs: None,
        contents: Contents::Groups(children),
    }
}

pub fn manifest_bytes(host: Scroll) -> Vec<u8> {
    manifest_of(vec![host])
}

pub fn manifest_of(hosts: Vec<Scroll>) -> Vec<u8> {
    to_bytes(&Manifest::from_scrolls(hosts, "test"))
}

impl Scroll {
    pub fn with_poll(mut self, secs: u64) -> Self {
        self.poll_secs = Some(secs);
        self
    }

    pub fn with_notifies(mut self, units: &[&str]) -> Self {
        self.notifies = units.iter().map(|unit| unit.to_string()).collect();
        self
    }

    pub fn with_policy(mut self, policy: Policy) -> Self {
        self.policy = Some(policy);
        self
    }
}
