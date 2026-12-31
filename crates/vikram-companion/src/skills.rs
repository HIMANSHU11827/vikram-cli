use std::sync::Mutex;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Skill {
    pub slug: String,
    pub title: String,
    pub steps: Vec<String>,
    pub learned: bool,
}

impl Skill {
    pub fn new(slug: impl Into<String>, title: impl Into<String>, steps: Vec<String>) -> Self {
        Self {
            slug: slug.into(),
            title: title.into(),
            steps,
            learned: false,
        }
    }
}

pub trait SkillStore: Send + Sync {
    fn save(&self, skill: Skill);
    fn list(&self) -> Vec<Skill>;
    fn read(&self, slug: &str) -> Option<Skill>;
    fn remove(&self, slug: &str) -> bool;
}

#[derive(Debug, Default)]
pub struct InMemorySkillStore {
    items: Mutex<Vec<Skill>>,
}

impl InMemorySkillStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl SkillStore for InMemorySkillStore {
    fn save(&self, skill: Skill) {
        let mut g = self.items.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(x) = g.iter_mut().find(|x| x.slug == skill.slug) {
            *x = skill;
        } else {
            g.push(skill);
        }
    }
    fn list(&self) -> Vec<Skill> {
        let g = self.items.lock().unwrap_or_else(|e| e.into_inner());
        g.clone()
    }
    fn read(&self, slug: &str) -> Option<Skill> {
        let g = self.items.lock().unwrap_or_else(|e| e.into_inner());
        g.iter().find(|x| x.slug == slug).cloned()
    }
    fn remove(&self, slug: &str) -> bool {
        let mut g = self.items.lock().unwrap_or_else(|e| e.into_inner());
        let before = g.len();
        g.retain(|x| x.slug != slug);
        g.len() < before
    }
}

pub fn should_learn(feedback: &str) -> bool {
    let t = feedback.to_lowercase();
    t.contains("that worked") || t.contains("save this") || t.contains("remember")
}

pub fn sounds_wrong(feedback: &str) -> bool {
    let t = feedback.to_lowercase();
    t.contains("wrong")
        || t.contains("didn't work")
        || t.contains("did not work")
        || t.contains("failed")
        || t.contains("nope")
}

pub fn sounds_right(feedback: &str) -> bool {
    let t = feedback.to_lowercase();
    t.contains("worked")
        || t.contains("right")
        || t.contains("correct")
        || t.contains("yes")
        || t.contains("good")
}

pub fn parse_skill_file(content: &str) -> Option<Skill> {
    let content = content.trim();
    if !content.starts_with("---") {
        return None;
    }
    let rest = &content[3..];
    let end = rest.find("---")?;
    let fm = &rest[..end];
    let body = &rest[end + 3..];

    let mut slug = None;
    let mut title = None;
    let mut learned = false;
    for line in fm.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            let k = k.trim();
            let v = v.trim().trim_matches('"').trim_matches('\'');
            match k {
                "slug" => slug = Some(v.to_string()),
                "title" => title = Some(v.to_string()),
                "learned" => learned = v.eq_ignore_ascii_case("true"),
                _ => {}
            }
        }
    }

    let slug = slug?;
    let title = title.unwrap_or_else(|| slug.clone());

    let mut steps = Vec::new();
    for line in body.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let step = line
            .trim_start_matches("- ")
            .trim_start_matches("* ")
            .trim()
            .to_string();
        if !step.is_empty() {
            steps.push(step);
        }
    }

    Some(Skill {
        slug,
        title,
        steps,
        learned,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_learn_detects() {
        assert!(should_learn("that worked great"));
        assert!(should_learn("please save this"));
        assert!(should_learn("remember this for later"));
        assert!(!should_learn("no thanks"));
    }

    #[test]
    fn sounds_helpers() {
        assert!(sounds_wrong("that was wrong"));
        assert!(sounds_wrong("it didn't work"));
        assert!(sounds_right("that worked"));
        assert!(sounds_right("correct!"));
    }

    #[test]
    fn parse_skill_file_basic() {
        let c = "---\nslug: foo\ntitle: Foo Skill\nlearned: true\n---\n- step one\n- step two\n";
        let s = parse_skill_file(c).unwrap();
        assert_eq!(s.slug, "foo");
        assert_eq!(s.title, "Foo Skill");
        assert!(s.learned);
        assert_eq!(s.steps, vec!["step one", "step two"]);
    }

    #[test]
    fn store_basic() {
        let store = InMemorySkillStore::new();
        let sk = Skill::new("a", "A", vec!["x".into()]);
        store.save(sk.clone());
        assert_eq!(store.list().len(), 1);
        assert!(store.read("a").is_some());
        store.save(Skill {
            learned: true,
            ..sk
        });
        assert!(store.read("a").unwrap().learned);
        assert!(store.remove("a"));
        assert!(store.read("a").is_none());
    }
}
