//! XML as text. What the SDK has goes into our files as it is, so an element keeps its attributes in their order.

use std::fmt::{self, Display, Formatter};

use roxmltree::Node;

/// For text and for a value between double quotes.
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            // a reader makes a space of these in a value
            '\n' | '\r' | '\t' => out.push_str(&format!("&#{};", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Text that MSBuild must not read as an expression either.
pub fn literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if "%$@;*?()'".contains(c) { out.push_str(&format!("%{:02X}", c as u32)) } else { out.push(c) }
    }
    escape(&out)
}

/// The text of a file under `targets/` with its `{{names}}` filled in. A name alone on a line is a block of lines, and the line goes when the block is empty.
/// The values must be XML already.
pub fn fill(template: &str, values: &[(&str, &str)]) -> String {
    let value = |name: &str| values.iter().find(|(known, _)| *known == name).unwrap_or_else(|| panic!("no value for {name}")).1;
    let mut out = String::new();
    for line in template.lines() {
        if let Some(name) = line.strip_prefix("{{").and_then(|rest| rest.strip_suffix("}}")).filter(|name| !name.contains('{')) {
            let block = value(name).trim_end_matches('\n');
            if !block.is_empty() {
                out.push_str(block);
                out.push('\n');
            }
            continue;
        }
        let mut rest = line;
        while let Some((before, (name, after))) = rest.split_once("{{").and_then(|(before, rest)| Some((before, rest.split_once("}}")?))) {
            out.push_str(before);
            out.push_str(value(name));
            rest = after;
        }
        out.push_str(rest);
        out.push('\n');
    }
    out
}

/// Without namespaces and comments.
#[derive(Clone)]
pub struct Element {
    pub name: String,
    pub attributes: Vec<(String, String)>,
    content: Vec<Content>,
}

#[derive(Clone)]
enum Content {
    Element(Element),
    Text(String),
}

impl Element {
    pub fn of(node: Node) -> Self {
        let content = node.children().filter_map(|child| match () {
            () if child.is_element() => Some(Content::Element(Self::of(child))),
            () if child.is_text() => child.text().map(|text| Content::Text(text.to_owned())),
            () => None,
        });
        Self { name: node.tag_name().name().to_owned(), attributes: attributes(node), content: content.collect() }
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.attributes.iter().find(|(known, _)| known == name).map(|(_, value)| value.as_str())
    }

    pub fn set(&mut self, name: &str, value: impl Into<String>) {
        match self.attributes.iter_mut().find(|(known, _)| known == name) {
            Some(attribute) => attribute.1 = value.into(),
            None => self.attributes.push((name.to_owned(), value.into())),
        }
    }
}

pub fn attributes(node: Node) -> Vec<(String, String)> {
    node.attributes().map(|attribute| (attribute.name().to_owned(), attribute.value().to_owned())).collect()
}

/// `a="1" b="2"`
pub fn in_tag(attributes: &[(String, String)]) -> String {
    attributes.iter().map(|(name, value)| format!(r#"{name}="{}""#, escape(value))).collect::<Vec<_>>().join(" ")
}

impl Display for Element {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "<{}", self.name)?;
        if !self.attributes.is_empty() {
            write!(f, " {}", in_tag(&self.attributes))?;
        }
        if self.content.is_empty() {
            return f.write_str(" />");
        }
        f.write_str(">")?;
        for content in &self.content {
            match content {
                Content::Element(element) => element.fmt(f)?,
                Content::Text(text) => f.write_str(&text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;"))?,
            }
        }
        write!(f, "</{}>", self.name)
    }
}

#[cfg(test)]
mod tests {
    use roxmltree::Document;

    use super::*;

    #[test]
    fn an_element_is_the_same_after_it_is_written() {
        let text = r#"<x:A xmlns:x="u" b="1 &lt; &quot;2&quot;&#10;" a="'"><!-- no --><B>1 &amp; 2</B> <C /></x:A>"#;
        let element = Element::of(Document::parse(text).unwrap().root_element());
        let written = r#"<A b="1 &lt; &quot;2&quot;&#10;" a="&apos;"><B>1 &amp; 2</B> <C /></A>"#;
        assert_eq!(element.to_string(), written);
        assert_eq!(Element::of(Document::parse(written).unwrap().root_element()).to_string(), written);
    }

    #[test]
    fn a_template() {
        let template = "<a b=\"{{b}}\" c=\"{{b}}\">\n{{lines}}\n{{none}}\n</a>\n";
        assert_eq!(fill(template, &[("b", "{{x}}"), ("lines", "1\n2\n"), ("none", "")]), "<a b=\"{{x}}\" c=\"{{x}}\">\n1\n2\n</a>\n");
    }

    #[test]
    fn a_path_is_no_expression() {
        assert_eq!(literal("/a b/$(x);'50%'&"), "/a b/%24%28x%29%3B%2750%25%27&amp;");
    }
}
