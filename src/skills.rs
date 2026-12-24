//! Loadouts served as MCP skills (SEP-2640), and as plain resources for
//! clients without that extension. rmcp's own catalog reads a directory;
//! the built-in loadouts are compiled in, so this one is in memory.

use crate::board::url_encode;
use crate::loadout::{EXAMPLES_DIR, Loadout, LoadoutSet, SKILL_FILE};
use rmcp::ErrorData;
use rmcp::model::{
    GetSkillResult, ReadResourceResult, Resource, ResourceContents, Skill, SkillFrontmatter,
    SkillResource, SkillResources,
};
use std::collections::BTreeMap;

const MARKDOWN: &str = "text/markdown";
const PYTHON: &str = "text/x-python";

struct File {
    text: String,
    mime: &'static str,
}

/// The skills of every loadout this instance can run. Fixed at startup.
#[derive(Default)]
pub struct Skills {
    skills: Vec<Skill>,
    /// Each `SKILL.md`; the rest are found through it.
    listed: Vec<Resource>,
    /// By URI. Only these can be read: a URI is never a path.
    files: BTreeMap<String, File>,
}

/// The URI of loadout `name`'s guide.
pub fn guide_uri(name: &str) -> String {
    format!("skill://scry/{}/{SKILL_FILE}", url_encode(name))
}

impl Skills {
    /// Panics if a loadout isn't a valid skill, which loading it checks.
    pub fn new(loadouts: &LoadoutSet, sandboxed: bool) -> Self {
        let mut all = Self::default();
        for name in loadouts.usable_names(sandboxed) {
            let loadout = loadouts.get(&name).expect("a listed loadout exists");
            all.add(loadout);
        }
        all
    }

    fn add(&mut self, loadout: &Loadout) {
        let uri = guide_uri(&loadout.name);
        let dir = uri.strip_suffix(SKILL_FILE).expect("ends with SKILL.md");
        let mut files = vec![(
            uri.clone(),
            File {
                text: loadout.skill_md.clone(),
                mime: MARKDOWN,
            },
        )];
        for example in &loadout.examples {
            let name = example
                .path
                .strip_prefix(EXAMPLES_DIR)
                .and_then(|p| p.strip_prefix('/'))
                .expect("examples are in examples/");
            files.push((
                format!("{dir}{EXAMPLES_DIR}/{}", url_encode(name)),
                File {
                    text: example.code.clone(),
                    mime: PYTHON,
                },
            ));
        }
        let manifest = files
            .iter()
            .map(|(uri, f)| SkillResource::from_bytes(uri, f.text.as_bytes()))
            .collect();
        let frontmatter: SkillFrontmatter =
            loadout.frontmatter().expect("checked when it was loaded");
        self.listed.push(
            Resource::new(&uri, &loadout.name)
                .with_description(&loadout.description)
                .with_mime_type(MARKDOWN)
                .with_size(loadout.skill_md.len() as u64),
        );
        let skill = Skill::new(uri, frontmatter, SkillResources::Files(manifest));
        if let Err(e) = skill.validate() {
            panic!("loadout {:?} is not a valid skill: {e}", loadout.name);
        }
        self.skills.push(skill);
        self.files.extend(files);
    }

    pub fn list(&self) -> Vec<Skill> {
        self.skills.clone()
    }

    pub fn get(&self, uri: &str) -> Result<GetSkillResult, ErrorData> {
        self.skills
            .iter()
            .find(|s| s.uri == uri)
            .map(|s| GetSkillResult::new(s.clone()))
            .ok_or_else(|| ErrorData::invalid_params(format!("unknown skill {uri}"), None))
    }

    pub fn resources(&self) -> Vec<Resource> {
        self.listed.clone()
    }

    pub fn read(&self, uri: &str) -> Result<ReadResourceResult, ErrorData> {
        let file = self
            .files
            .get(uri)
            .ok_or_else(|| ErrorData::resource_not_found(format!("{uri} not found"), None))?;
        let contents = ResourceContents::text(&file.text, uri).with_mime_type(file.mime);
        Ok(ReadResourceResult::new(vec![contents]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loadout::load_dir;

    /// Every field a loadout may have, and awkward example names.
    #[test]
    fn a_user_loadout_keeps_its_whole_frontmatter_and_its_examples() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("mine");
        std::fs::create_dir_all(dir.join("examples")).unwrap();
        let skill_md = "---\nname: mine\ndescription: A valid loadout.\nlicense: MIT\n\
            compatibility: scry\nmetadata:\n  author: me\nallowed-tools: python\n---\nHello.\n";
        std::fs::write(dir.join("SKILL.md"), skill_md).unwrap();
        std::fs::write(dir.join("loadout.toml"), "").unwrap();
        std::fs::write(dir.join("examples/two words 100%.py"), "1\n").unwrap();
        let mut skills = Skills::default();
        skills.add(&load_dir(&dir).unwrap());

        let uri = guide_uri("mine");
        let got = serde_json::to_value(skills.get(&uri).unwrap()).unwrap();
        assert_eq!(
            got["skill"]["frontmatter"],
            serde_json::json!({
                "name": "mine",
                "description": "A valid loadout.",
                "license": "MIT",
                "compatibility": "scry",
                "metadata": {"author": "me"},
                "allowed-tools": "python",
            })
        );
        let example = "skill://scry/mine/examples/two%20words%20100%25.py";
        let files: Vec<&str> = got["skill"]["resources"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["uri"].as_str().unwrap())
            .collect();
        assert_eq!(files, [uri.as_str(), example]);
        assert!(skills.read(example).is_ok());
        assert!(skills.get("skill://scry/other/SKILL.md").is_err());
    }

    /// Built-in guides name their examples, which `resources/list` doesn't.
    #[test]
    fn guides_name_their_examples() {
        for loadout in LoadoutSet::builtin().iter() {
            for example in &loadout.examples {
                assert!(
                    loadout.skill_md.contains(&example.path),
                    "{} doesn't mention {}",
                    loadout.name,
                    example.path
                );
            }
        }
    }
}
