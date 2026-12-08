const TAG_DELIMITER: char = '@';

pub const SERVER_ROUTE_NAME: &str = "server";
pub const CLIENT_ROUTE_NAME: &str = "client";

#[derive(Debug, PartialEq, Eq)]
pub struct ParsedStem {
    pub baseName: String,
    pub route: Option<String>,
    pub warning: Option<String>,
}

pub fn parseStem(fileStem: &str, isKnownRoute: &dyn Fn(&str) -> bool) -> ParsedStem {
    let untagged = |warning: Option<String>| ParsedStem {
        baseName: fileStem.trim().to_string(),
        route: None,
        warning,
    };

    let Some((rawBaseName, rawTag)) = fileStem.rsplit_once(TAG_DELIMITER) else {
        return untagged(None);
    };

    let tag = rawTag.trim().to_lowercase();
    if !isKnownRoute(&tag) {
        return untagged(Some(format!(
            "unknown tag @{}, treating the file as untagged",
            rawTag.trim()
        )));
    }

    let baseName = rawBaseName.trim().to_string();
    let warning = baseName
        .is_empty()
        .then(|| format!("missing a name before @{tag}, file ignored"));

    ParsedStem {
        baseName,
        route: Some(tag),
        warning,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn isKnown(tag: &str) -> bool {
        matches!(tag, "server" | "client" | "gui")
    }

    fn parsed(fileStem: &str) -> (String, Option<String>) {
        let result = parseStem(fileStem, &isKnown);
        (result.baseName, result.route)
    }

    #[test]
    fn untaggedStemHasNoRoute() {
        assert_eq!(parsed("combat"), ("combat".into(), None));
    }

    #[test]
    fn tagsAreStripped() {
        assert_eq!(
            parsed("combat@server"),
            ("combat".into(), Some("server".into()))
        );
        assert_eq!(parsed("hud@gui"), ("hud".into(), Some("gui".into())));
    }

    #[test]
    fn whitespaceAndCaseAreTolerated() {
        assert_eq!(
            parsed("name@ client"),
            ("name".into(), Some("client".into()))
        );
        assert_eq!(
            parsed("name @server"),
            ("name".into(), Some("server".into()))
        );
        assert_eq!(
            parsed("name@CLIENT "),
            ("name".into(), Some("client".into()))
        );
    }

    #[test]
    fn lastDelimiterWins() {
        assert_eq!(parsed("a@b@server"), ("a@b".into(), Some("server".into())));
    }

    #[test]
    fn unknownTagKeepsFullNameAndWarns() {
        let result = parseStem("name@foo", &isKnown);
        assert_eq!(result.baseName, "name@foo");
        assert_eq!(result.route, None);
        assert!(result.warning.is_some());
    }

    #[test]
    fn missingNameWarnsWithEmptyBase() {
        let result = parseStem("@server", &isKnown);
        assert!(result.baseName.is_empty());
        assert!(result.warning.is_some());
    }
}
