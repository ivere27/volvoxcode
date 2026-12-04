use std::collections::BTreeSet;

use crate::tool_codec::ToolParseError;

use super::events::ToolCallRequest;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedResponse {
    pub calls: Vec<ToolCallRequest>,
    pub malformed: Vec<String>,
    pub parse_error: Option<ToolParseError>,
}

pub fn parse_response_with_tools(
    response: &str,
    allowed_tools: &BTreeSet<String>,
) -> ParsedResponse {
    match crate::tool_codec::parse_with_tools(response, Some(allowed_tools)) {
        Ok((calls, _)) => ParsedResponse {
            calls,
            malformed: vec![],
            parse_error: None,
        },
        Err(error) => ParsedResponse {
            calls: vec![],
            malformed: vec![error.to_string()],
            parse_error: Some(error),
        },
    }
}

pub fn parse_response(response: &str) -> ParsedResponse {
    match crate::tool_codec::parse_with_tools(response, None) {
        Ok((calls, _)) => ParsedResponse {
            calls,
            malformed: vec![],
            parse_error: None,
        },
        Err(error) => ParsedResponse {
            calls: vec![],
            malformed: vec![error.to_string()],
            parse_error: Some(error),
        },
    }
}

pub fn parse_tool_calls(response: &str) -> Vec<ToolCallRequest> {
    parse_response(response).calls
}
