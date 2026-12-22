use serde::{Deserialize, Serialize};

pub const MAX_ELEMENTS: usize = 1000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Element {
    pub id: String,
    pub role: String,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Element {
    pub fn bounds(&self) -> (i32, i32, u32, u32) { (self.x, self.y, self.width, self.height) }
    pub fn contains_point(&self, px: i32, py: i32) -> bool {
        px >= self.x && py >= self.y && px < self.x + self.width as i32 && py < self.y + self.height as i32
    }
    pub fn center(&self) -> (i32, i32) {
        (self.x + self.width as i32 / 2, self.y + self.height as i32 / 2)
    }
}

pub struct ElementResolver;

impl ElementResolver {
    pub fn resolve(ref_str: &str, table: &ElementTable) -> Option<Element> {
        let s = ref_str.trim();
        if let Some(num) = s.strip_prefix('#') {
            if let Ok(n) = num.trim().parse::<usize>() {
                if n >= 1 && n <= table.elements.len() {
                    return Some(table.elements[n - 1].clone());
                }
                // also match by id
                return table.elements.iter().find(|e| e.id == num.trim()).cloned();
            }
        }
        let lower = s.to_lowercase();
        table.elements.iter().find(|e| {
            e.name.to_lowercase().contains(&lower) || e.role.to_lowercase().contains(&lower)
        }).cloned()
    }
}

#[derive(Debug, Clone, Default)]
pub struct ElementTable {
    pub elements: Vec<Element>,
}

impl ElementTable {
    pub fn new() -> Self { Self { elements: Vec::new() } }
    pub fn insert(&mut self, el: Element) {
        if self.elements.len() < MAX_ELEMENTS { self.elements.push(el); }
    }
    pub fn find_by_role(&self, role: &str) -> Vec<&Element> {
        self.elements.iter().filter(|e| e.role == role).collect()
    }
    pub fn find_by_name(&self, name: &str) -> Option<&Element> {
        self.elements.iter().find(|e| e.name == name)
    }
    pub fn visible_elements(&self) -> Vec<&Element> {
        self.elements.iter().collect()
    }
    pub fn count(&self) -> usize {
        self.elements.len()
    }
    pub fn parse(input: &str) -> Self {
        // Try JSON array of objects first
        if let Ok(v) = serde_json::from_str::<Vec<Element>>(input) {
            let mut t = Self::new();
            for el in v { t.insert(el); }
            return t;
        }
        // Fallback: lines "id|role|name|x|y|w|h"
        let mut t = Self::new();
        for line in input.lines() {
            let parts: Vec<&str> = line.split('|').collect();
            if parts.len() >= 7 {
                if let (Ok(x), Ok(y), Ok(w), Ok(h)) = (parts[3].parse(), parts[4].parse(), parts[5].parse(), parts[6].parse()) {
                    t.insert(Element { id: parts[0].into(), role: parts[1].into(), name: parts[2].into(), x, y, width: w, height: h });
                }
            }
        }
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resolver_numeric() {
        let mut t = ElementTable::new();
        t.insert(Element { id: "1".into(), role: "button".into(), name: "OK".into(), x:0,y:0,width:10,height:10 });
        let e = ElementResolver::resolve("#1", &t).unwrap();
        assert_eq!(e.name, "OK");
    }
    #[test]
    fn bounds_helpers() {
        let e = Element { id: "1".into(), role: "button".into(), name: "OK".into(), x:5,y:5,width:10,height:10 };
        assert!(e.contains_point(6,6));
        assert!(!e.contains_point(0,0));
        assert_eq!(e.center(), (10,10));
    }
    #[test]
    fn visible_and_count() {
        let mut t = ElementTable::new();
        t.insert(Element { id: "1".into(), role: "button".into(), name: "OK".into(), x:0,y:0,width:10,height:10 });
        assert_eq!(t.visible_elements().len(), 1);
        assert_eq!(t.count(), 1);
    }
}