// Minimal self-contained OpenAI Chat Completions protocol for the Zero-Omni external agent.
// Zero references to `presets/` or `modules/`.

fn reject(code, message) {
    fail(#{
        category: "protocol",
        message: message,
        status: (),
        retryable: false,
        retry_after_ms: (),
        code: code,
        details: ()
    });
}

fn try_json(text) {
    try { return #{ok: true, value: json_parse(text)}; }
    catch (error) { return #{ok: false, value: ()}; }
}

fn settings(request) { request.settings ?? #{} }

fn raw_excerpt(text) {
    if type_of(text) != "string" { return ""; }
    if text.len() > 1024 { text.sub_string(0, 1024) } else { text }
}

fn text_value(value) {
    if type_of(value) == "string" { value } else { json_stringify(value) }
}

fn tool_text(message) {
    let content = message.content;
    let typed = type_of(content) == "map" && content.len() == 3
        && type_of(content.tool_id) == "string" && content.contains("value")
        && type_of(content.model_output) == "array";
    let payload = if typed { content.value } else { content };
    let blocks = if typed { content.model_output } else { () };
    if blocks == () && type_of(payload) == "map" { blocks = payload.content; }
    blocks = blocks ?? [];
    if type_of(blocks) != "array" { blocks = []; }
    let text = "";
    for block in blocks {
        if block.type == "text" {
            if text != "" { text += "\n"; }
            text += block.text;
        } else {
            if text != "" { text += "\n"; }
            text += json_stringify(block);
        }
    }
    if text == "" { text = text_value(payload); }
    if message.is_error { "Tool error: " + text } else { text }
}

fn check_index(index) {
    if type_of(index) != "i64" || index < 0 || index >= 256 {
        reject("stream_index", "provider tool call index out of bounds");
    }
}

fn admit(request, endpoint, max_requests) {
    let s = settings(request);
    let names = [];
    for tool in request.tools {
        if names.contains(tool.function.name) {
            reject("duplicate_tool", "tool names must be unique");
        }
        names.push(tool.function.name);
    }
    if max_requests != () && 1 > max_requests {
        reject("invalid_settings", "protocol request limit exceeded");
    }
    let output = s.max_output_tokens ?? endpoint?.max_output_tokens;
    #{max_requests: 1, max_output_tokens: output}
}

fn history(messages) {
    for message in messages {
        if message.role == "opaque" && (
            message.provider != "external.chat_completions/v1"
            || type_of(message.value) != "map"
            || message.value.role != "assistant"
        ) {
            return false;
        }
    }
    true
}

fn chat_messages(messages) {
    if !history(messages) {
        reject("opaque_history", "unsupported foreign native history");
    }
    let result = [];
    for message in messages {
        switch message.role {
            "opaque" => result.push(message.value),
            "system" | "user" => result.push(#{role: message.role, content: message.content}),
            "user_parts" => {
                let parts = [];
                for part in message.content {
                    if part.type == "text" { parts.push(#{type: "text", text: part.text}); }
                    else { reject("input_part", "unsupported input part"); }
                }
                result.push(#{role: "user", content: parts});
            }
            "assistant" => {
                let item = #{role: "assistant", content: message.content};
                let calls = [];
                for invocation in message.tool_calls {
                    calls.push(#{
                        id: invocation.id,
                        type: "function",
                        function: #{
                            name: invocation.name,
                            arguments: json_stringify(invocation.arguments)
                        }
                    });
                }
                if calls.len() > 0 { item.tool_calls = calls; }
                result.push(item);
            }
            "tool" => {
                result.push(#{
                    role: "tool",
                    tool_call_id: message.call_id,
                    content: tool_text(message)
                });
            }
            _ => reject("message_role", "unsupported canonical message role")
        }
    }
    result
}

fn make_exchange(model, request, admission) {
    let s = settings(request);
    let streaming = s.stream ?? true;
    let body = #{
        model: model,
        messages: chat_messages(request.messages),
        stream: streaming
    };
    if streaming {
        body.stream_options = #{include_usage: true};
    }
    if request.tools.len() > 0 {
        body.tools = request.tools;
    }
    let output = s.max_output_tokens ?? admission.max_output_tokens;
    if output != () { body.max_completion_tokens = output; }
    if s.temperature != () { body.temperature = s.temperature; }
    if s.reasoning_effort != () { body.reasoning_effort = s.reasoning_effort; }
    if s.tool_choice != () {
        body.tool_choice = if type_of(s.tool_choice) == "map" {
            #{type: "function", function: #{name: s.tool_choice.function}}
        } else {
            s.tool_choice
        };
    }
    #{
        path: "chat/completions",
        body: body,
        mode: if streaming { "sse" } else { "json" },
        state: #{
            model: model,
            request: request,
            admission: admission,
            message: #{role: "assistant", content: ""},
            calls: [],
            usage: #{},
            metadata: #{},
            stop: (),
            seen: false
        }
    }
}

fn http_error(args) {
    let decoded = try_json(args.body);
    let code = "http_" + args.status.to_string();
    if decoded.ok && type_of(decoded.value) == "map" {
        let value = decoded.value.error ?? decoded.value;
        if type_of(value) == "map" {
            code = (value.code ?? value.type ?? code).to_string();
        }
    }
    let category = if args.status == 401 || args.status == 403 {
        "authentication"
    } else if args.status == 429 {
        "rate_limit"
    } else {
        "http"
    };
    fail(#{
        category: category,
        message: "provider rejected request",
        status: args.status,
        retryable: args.status == 429 || (args.status >= 500 && args.status <= 599),
        retry_after_ms: args.retry_after_ms,
        code: code,
        details: ()
    });
}

fn event(state, frame) {
    if frame.data == "[DONE]" {
        if !state.seen {
            reject("empty_response", "Chat Completions stream contained no assistant response");
        }
        return #{state: state, deltas: [], finished: true};
    }
    let data = json_parse(frame.data);
    if data.error != () {
        fail(#{
            category: "provider",
            message: "provider stream failed",
            status: (),
            retryable: false,
            retry_after_ms: (),
            code: (data.error.code ?? data.error.type ?? "stream_error").to_string(),
            details: ()
        });
    }
    let deltas = [];
    for key in data.keys() {
        if key != "choices" && key != "usage" {
            state.metadata[key] = data[key];
        }
    }
    if data.usage != () { state.usage = data.usage; }
    if frame.event == "json" {
        if data.choices == () || data.choices.len() != 1 || data.choices[0].message.role != "assistant" {
            reject("completion_choices", "one assistant completion is required");
        }
        state.message = data.choices[0].message;
        state.stop = data.choices[0].finish_reason;
        state.seen = true;
        return #{state: state, deltas: [], finished: true};
    }
    for choice in data.choices ?? [] {
        if choice.index != 0 {
            reject("completion_choices", "multiple completion choices are not supported");
        }
        let delta = choice.delta ?? #{};
        state.seen = true;
        if choice.finish_reason != () { state.stop = choice.finish_reason; }
        for key in delta.keys() {
            let value = delta[key];
            if value == () || key == "tool_calls" { continue; }
            if key == "role" {
                if value != "assistant" { reject("message_role", "provider changed assistant role"); }
            } else if type_of(value) == "string" {
                state.message[key] = (state.message[key] ?? "") + value;
                if key == "content" { deltas.push(#{kind: "text", text: value}); }
                else if key == "reasoning_content" || key == "reasoning" {
                    deltas.push(#{kind: "reasoning", text: value});
                }
            } else {
                state.message[key] = value;
            }
        }
        for invocation in delta.tool_calls ?? [] {
            check_index(invocation.index);
            while state.calls.len() <= invocation.index { state.calls.push(()); }
            let stored = state.calls[invocation.index] ?? #{
                id: "",
                type: "function",
                function: #{name: "", arguments: ""}
            };
            let fn_delta = invocation.function ?? #{};
            if invocation.id != () {
                if stored.id != "" && stored.id != invocation.id {
                    reject("tool_identity", "provider changed streamed tool call id");
                }
                stored.id = invocation.id;
            }
            if fn_delta.name != () && stored.function.name != fn_delta.name {
                stored.function.name += fn_delta.name;
            }
            if fn_delta.arguments != () {
                stored.function.arguments += fn_delta.arguments;
            }
            state.calls[invocation.index] = stored;
            deltas.push(#{
                kind: "tool_call",
                index: invocation.index,
                id: invocation.id,
                name: fn_delta.name,
                arguments: fn_delta.arguments
            });
        }
    }
    #{state: state, deltas: deltas, finished: false}
}

fn parse_tool_call(id, name, arguments) {
    if type_of(id) != "string" || id == "" || type_of(name) != "string" || name == "" {
        reject("tool_call", "provider tool call requires nonempty id and name");
    }
    let raw = if type_of(arguments) == "string" { arguments } else { json_stringify(arguments) };
    let trimmed = raw;
    trimmed.trim();
    if trimmed == "" {
        return #{invocation: #{id: id, name: name, arguments: #{}}, malformed: ()};
    }
    let res = json_parse_detailed(raw);
    if !res.ok {
        let repaired = json_repair_lexical(raw);
        if repaired != raw {
            res = json_parse_detailed(repaired);
        }
    }
    if res.ok && type_of(res.value) == "map" {
        return #{invocation: #{id: id, name: name, arguments: res.value}, malformed: ()};
    }
    let msg = if res.ok { "tool arguments must be a JSON object" } else { res.error };
    #{
        invocation: #{id: id, name: name, arguments: #{}},
        malformed: #{message: msg, line: res.line, column: res.column, raw_excerpt: raw_excerpt(raw)}
    }
}

fn token_count(usage, key) {
    if type_of(usage) != "map" || !usage.contains(key) {
        reject("usage_unavailable", "provider completion is missing token usage: " + key);
    }
    if type_of(usage[key]) != "i64" || usage[key] < 0 {
        reject("usage_invalid", "provider token usage must be a nonnegative integer");
    }
    usage[key]
}

fn final_response(state) {
    if state.calls.len() > 0 {
        let complete = [];
        for invocation in state.calls {
            if invocation == () { reject("tool_call", "gap in streamed tool call indices"); }
            complete.push(invocation);
        }
        state.message.tool_calls = complete;
    }
    let calls = [];
    let malformed = #{};
    let kept_raw = [];
    for invocation in state.message.tool_calls ?? [] {
        let entry = parse_tool_call(invocation.id, invocation.function.name, invocation.function.arguments);
        calls.push(entry.invocation);
        let sanitized = invocation;
        if entry.malformed != () {
            malformed[entry.invocation.id] = entry.malformed;
            sanitized.function.arguments = "{}";
        } else {
            sanitized.function.arguments = json_stringify(entry.invocation.arguments);
        }
        kept_raw.push(sanitized);
    }
    if state.message.contains("tool_calls") {
        if kept_raw.len() > 0 { state.message.tool_calls = kept_raw; }
        else { state.message.remove("tool_calls"); }
    }
    let output = state.message.content ?? "";
    if type_of(output) != "string" {
        reject("completion_content", "assistant content must be text or null");
    }
    let refusal = state.message.refusal;
    if output == "" && calls.len() == 0 && refusal == () {
        reject("empty_response", "Chat Completions returned no text or tool call");
    }
    state.metadata.usage = state.usage;
    let res = #{
        output: output,
        tool_calls: calls,
        messages: [#{role: "opaque", provider: "external.chat_completions/v1", value: state.message}],
        input_tokens: token_count(state.usage, "prompt_tokens"),
        output_tokens: token_count(state.usage, "completion_tokens"),
        info: #{
            stop_reason: state.stop,
            refusal: refusal,
            structured_output: (),
            provider: #{native: state.metadata}
        }
    };
    if malformed.len() > 0 {
        res.malformed_tool_calls = malformed;
    }
    #{response: res}
}

switch args.phase {
    "admit" => admit(args.request, args.endpoint_limits, args.max_requests),
    "history" => history(args.messages),
    "http_error" => http_error(args),
    "request" => make_exchange(args.model, args.request, args.admission),
    "event" => event(args.state, args.frame),
    "finish" => final_response(args.state),
    _ => reject("phase", "unknown model protocol phase")
}
