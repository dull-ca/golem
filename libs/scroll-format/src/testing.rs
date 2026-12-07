use crate::{to_bytes, Contents, Glyph, Manifest, Scroll};

pub fn service(unit: &str) -> Glyph {
    Glyph::SystemdService { unit: unit.into() }
}

pub fn leaf(name: &str, glyphs: Vec<Glyph>) -> Scroll {
    Scroll {
        name: name.into(),
        policy: None,
        notifies: vec![],
        contents: Contents::Glyphs(glyphs),
    }
}

pub fn branch(name: &str, children: Vec<Scroll>) -> Scroll {
    Scroll {
        name: name.into(),
        policy: None,
        notifies: vec![],
        contents: Contents::Groups(children),
    }
}

pub fn manifest_bytes(host: Scroll) -> Vec<u8> {
    to_bytes(&Manifest::from_scrolls(vec![host], "test"))
}
