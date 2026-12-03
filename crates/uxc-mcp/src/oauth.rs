//! Small OAuth parsing helpers shared by the MCP transport kernel.

/// Extract the RFC 9728 `resource_metadata` URL from a
/// `WWW-Authenticate` header value.
pub fn parse_resource_metadata_from_www_authenticate(header: &str) -> Option<String> {
    parse_parameter_value(header, "resource_metadata")
}

fn parse_parameter_value(header: &str, name: &str) -> Option<String> {
    let needle = format!("{}=\"", name);
    let start = header.find(&needle)? + needle.len();
    let remaining = &header[start..];
    let end = remaining.find('"')?;
    Some(remaining[..end].to_string())
}
