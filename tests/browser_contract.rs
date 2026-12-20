use serde_json::{json, Value};
use volvoxcode::{adapter, browser_host as browser, cdp::CdpClient};
fn eval(cdp: &mut CdpClient, script: &str) -> Value {
    let v = cdp
        .call(
            "Runtime.evaluate",
            json!({"expression":script,"returnByValue":true}),
        )
        .unwrap();
    assert!(v.get("exceptionDetails").is_none(), "{v}");
    v["result"]["value"].clone()
}
fn action(cdp: &mut CdpClient, op: &str) -> Value {
    eval(
        cdp,
        &format!(
            "({})({})",
            adapter::script("driver.js").unwrap(),
            json!({"op":op})
        ),
    )
}

#[test]
#[ignore = "requires local Chrome CDP; response fixtures only, no provider requests"]
fn tool_urls_survive_provider_autolinks_without_changing_prose_or_code_examples() {
    fn escape(text: &str) -> String {
        text.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    }
    fn set_response(cdp: &mut CdpClient, content: &str) {
        let tree = cdp.call("Page.getFrameTree", json!({})).unwrap();
        cdp.call("Page.setDocumentContent", json!({
            "frameId":tree["frameTree"]["frame"]["id"],
            "html":format!("<!doctype html><html><body><model-response><message-content data-testid='assistant-message' data-message-author-role='assistant'>{content}</message-content></model-response></body></html>")
        })).unwrap();
    }
    let port = std::env::var("VOLVOXCODE_TEST_PORT")
        .unwrap_or_else(|_| "9222".into())
        .parse()
        .unwrap();
    let target = browser::create_tab(port, "about:blank").unwrap();
    struct Close(u16, String);
    impl Drop for Close {
        fn drop(&mut self) {
            let _ = browser::close_tab(self.0, &self.1);
        }
    }
    let _close = Close(port, target.id.clone());
    let mut cdp =
        CdpClient::connect(port, &browser::ws_path_from_url(&target.ws_url).unwrap()).unwrap();
    let urls = [
        "https://search.example.com/search?query=french+restaurants&page=1",
        "https://places.example.org/restaurants?query=french%20restaurants&name=caf%C3%A9",
        "https://maps.example.net/search?q=french%20restaurants#results",
    ];
    let payload = json!({"tool_calls":[
        {"tool":"web_fetch","args":{"url":urls[0]}},
        {"tool":"browser_fetch","args":{"url":urls[1],"wait_ms":2500}},
        {"tool":"browser_control","args":{"action":"open","url":urls[2],"wait_ms":3000}}
    ]});
    let original = format!("```json\n{payload}\n```");
    let expected = volvoxcode::tools::codec::parse(&original).unwrap().0;
    let link = "<a href='https://example.com/destination'>https://example.com/label</a>";
    let prose_link = "[https://example.com/label](https://example.com/destination)";
    for provider in ["gemini-web", "claude-web", "chatgpt-web"] {
        let script = adapter::script_for(provider, "extract-response.js").unwrap();
        let content = format!(
            "<p>Before {link}</p><pre><code class='language-json'>{}</code></pre>\
             <p>After {link}</p>",
            escape(&payload.to_string())
        );
        set_response(&mut cdp, &content);
        let result = eval(&mut cdp, &script);
        let text = result["text"].as_str().unwrap();
        let (calls, prose) = volvoxcode::tools::codec::parse(text).unwrap();
        assert_eq!(&calls[..3], expected.as_slice(), "{provider}: {text}");
        assert_eq!(calls.len(), 3);
        assert!(prose.contains(&format!("Before {prose_link}")));
        assert!(prose.contains(&format!("After {prose_link}")));
        for (call, url) in calls.iter().zip(urls) {
            let actual = call.args["url"].as_str().unwrap();
            assert_eq!(actual, url);
            assert!(volvoxcode::web::validate_http_url(actual, false).is_ok());
        }

        // Links inside tables still undergo normal Markdown table escaping.
        set_response(&mut cdp, "<table><tr><th>Link</th></tr><tr><td><a href='https://example.com/destination'>https://example.com/a|b</a></td></tr></table>");
        let result = eval(&mut cdp, &script);
        assert!(result["text"]
            .as_str()
            .unwrap()
            .contains("[https://example.com/a\\|b](https://example.com/destination)"));
    }
}

#[test]
#[ignore = "requires local Chrome CDP; synthetic fixtures only"]
fn provider_controls_and_completion_do_not_depend_on_display_labels() {
    let port = std::env::var("VOLVOXCODE_TEST_PORT")
        .unwrap_or_else(|_| "9222".into())
        .parse()
        .unwrap();
    let target = browser::create_tab(port, "about:blank").unwrap();
    struct Close(u16, String);
    impl Drop for Close {
        fn drop(&mut self) {
            let _ = browser::close_tab(self.0, &self.1);
        }
    }
    let _close = Close(port, target.id.clone());
    let mut cdp =
        CdpClient::connect(port, &browser::ws_path_from_url(&target.ws_url).unwrap()).unwrap();
    for (provider, send, stop, copy) in [
        (
            "claude-web",
            "chat-input-send",
            "chat-input-stop",
            "action-bar-retry",
        ),
        (
            "claude-web",
            "send-button",
            "stop-button",
            "action-bar-copy",
        ),
        (
            "chatgpt-web",
            "send-button",
            "stop-button",
            "copy-turn-action-button",
        ),
        ("chatgpt-web", "", "", "good-response-turn-action-button"),
    ] {
        let html = format!(
            r##"<!doctype html><html><body>
          <button aria-label="Stop" onclick="actions.push('wrong-stop')">Stop</button>
          <button aria-label="Send" onclick="actions.push('wrong-send')">Send</button>
          <form><button type="submit" onclick="actions.push('wrong-submit')">Send</button></form>
          <form data-chatgpt-composer onsubmit="return false"><fieldset>
            <div data-testid="chat-input" data-composer-markdown contenteditable="true"></div>
            <button id="send" data-testid="{send}" type="submit" aria-label="Unspecified" onclick="actions.push('send')">Unspecified</button>
            <button id="stop" data-testid="{stop}" type="button" hidden aria-label="Unspecified" onclick="actions.push('stop')"><svg class="icon-primary-action"><path d="M4.5 5.75C4.5 5.05964 5.05964 4.5 5.75 4.5H14.25C14.9404 4.5 15.5 5.05964 15.5 5.75V14.25C15.5 14.9404 14.9404 15.5 14.25 15.5H5.75C5.05964 15.5 4.5 14.9404 4.5 14.25V5.75Z"/></svg></button>
            <button type="button" onclick="actions.push('wrong-voice')"><svg class="icon-primary-action"><use href="#voice-icon"/></svg></button>
          </fieldset></form>
          <div data-testid="conversation">
            <article><div data-testid="assistant-message" data-message-author-role="assistant">Previous<button data-testid="{copy}">Unspecified</button></div></article>
            <article id="turn"><div id="response" data-testid="assistant-message" data-message-author-role="assistant"><p>Latest</p><button data-testid="{copy}" aria-label="Unspecified">Unspecified</button></div></article>
          </div>
        </body></html>"##
        );
        let tree = cdp.call("Page.getFrameTree", json!({})).unwrap();
        cdp.call(
            "Page.setDocumentContent",
            json!({"frameId":tree["frameTree"]["frame"]["id"],"html":html}),
        )
        .unwrap();
        eval(&mut cdp, "window.actions=[]");
        let driver = adapter::script_for(provider, "driver.js").unwrap();
        let extract = adapter::script_for(provider, "extract-response.js").unwrap();
        let run =
            |cdp: &mut CdpClient, op: &str| eval(cdp, &format!("({driver})({})", json!({"op":op})));
        assert_eq!(run(&mut cdp, "probe")["generating"], false, "{provider}");
        assert_eq!(run(&mut cdp, "prepare")["ok"], true);
        assert_eq!(run(&mut cdp, "send")["ok"], true);
        assert_eq!(eval(&mut cdp, "actions"), json!(["send"]));
        let response = eval(&mut cdp, &extract);
        assert_eq!(response["hasStop"], false);
        assert_eq!(response["hasActionBar"], true);
        eval(&mut cdp, "document.getElementById('send').disabled=true");
        assert_eq!(run(&mut cdp, "send")["ok"], false);

        eval(&mut cdp, "document.getElementById('stop').hidden=false");
        assert_eq!(run(&mut cdp, "probe")["generating"], true);
        assert_eq!(run(&mut cdp, "prepare")["ok"], false);
        let response = eval(&mut cdp, &extract);
        assert_eq!(response["hasStop"], true);
        assert_eq!(response["hasActionBar"], false);
        assert_eq!(run(&mut cdp, "stop")["ok"], true);
        assert_eq!(eval(&mut cdp, "actions"), json!(["send", "stop"]));

        // An earlier response's actions must not mark the latest one complete.
        eval(&mut cdp, "document.getElementById('stop').remove();document.querySelector('#response button').remove()");
        assert_eq!(eval(&mut cdp, &extract)["hasActionBar"], false);
        let state = if provider == "claude-web" {
            "document.getElementById('response').setAttribute('data-is-streaming','true')"
        } else {
            "document.getElementById('turn').setAttribute('data-talvt-turn-state','streaming')"
        };
        eval(&mut cdp, state);
        assert_eq!(eval(&mut cdp, &extract)["hasStop"], true);
        if provider == "chatgpt-web" {
            eval(
                &mut cdp,
                "document.getElementById('turn').setAttribute('data-talvt-turn-state','complete')",
            );
            assert_eq!(eval(&mut cdp, &extract)["hasActionBar"], true);
        }
    }
}

// Legacy Angular Gemini Web contract (remove together with the LEGACY block in extract-response.js).
#[test]
#[ignore = "requires a local Chrome CDP endpoint; fixture only, no Google requests"]
fn locale_independent_ui_and_markdown_contract() {
    let port = std::env::var("VOLVOXCODE_TEST_PORT")
        .unwrap_or("9222".into())
        .parse()
        .unwrap();
    let target = browser::create_tab(port, "about:blank").unwrap();
    struct Close(u16, String);
    impl Drop for Close {
        fn drop(&mut self) {
            let _ = browser::close_tab(self.0, &self.1);
        }
    }
    let _close = Close(port, target.id.clone());
    let mut cdp =
        CdpClient::connect(port, &browser::ws_path_from_url(&target.ws_url).unwrap()).unwrap();
    for label in ["Stop", "停止", "Arrêter", "Anhalten", "توقف"] {
        let html = format!(
            r#"<!doctype html><html><body>
        <rich-textarea><div contenteditable="true"></div></rich-textarea>
        <button data-test-id="send-button" aria-label="{label}" onclick="window.sent=(window.sent||0)+1">{label}</button>
        <temp-chat-button><gem-icon-button class="temp-chat-on"><button aria-label="{label}"></button></gem-icon-button></temp-chat-button>
        <model-response><message-content><p>Text</p><code-block><div class="code-block-decoration"><span>任意の表示</span></div><pre><code data-test-id="code-content">{{"tool":"read_file","args":{{"path":"a"}}}}</code></pre></code-block></message-content><button><mat-icon fonticon="content_copy"></mat-icon></button></model-response>
        <button class="unrelated" aria-label="Stop">unrelated</button>
        </body></html>"#
        );
        let tree = cdp.call("Page.getFrameTree", json!({})).unwrap();
        cdp.call(
            "Page.setDocumentContent",
            json!({"frameId":tree["frameTree"]["frame"]["id"],"html":html}),
        )
        .unwrap();
        eval(&mut cdp, "window.sent=0");
        assert_eq!(action(&mut cdp, "probe")["temporary"], true);
        assert_eq!(action(&mut cdp, "prepare")["ok"], true);
        assert_eq!(action(&mut cdp, "send")["ok"], true);
        assert_eq!(eval(&mut cdp, "window.sent"), 1);
        let extracted = eval(&mut cdp, &adapter::script("extract-response.js").unwrap());
        assert_eq!(extracted["hasStop"], false);
        assert_eq!(extracted["hasActionBar"], true);
        let (calls, text) =
            volvoxcode::tools::codec::parse(extracted["text"].as_str().unwrap()).unwrap();
        assert!(calls.is_empty());
        assert!(text.contains("read_file"));
        eval(
            &mut cdp,
            r#"document.querySelector('message-content').innerHTML='<pre><code class="language-json">{&quot;tool_calls&quot;:[{&quot;tool&quot;:&quot;read_file&quot;,&quot;args&quot;:{&quot;path&quot;:&quot;a&quot;}}]}</code></pre>'"#,
        );
        let marked = eval(&mut cdp, &adapter::script("extract-response.js").unwrap());
        assert_eq!(
            volvoxcode::tools::codec::parse(marked["text"].as_str().unwrap())
                .unwrap()
                .0
                .len(),
            1
        );
        eval(&mut cdp,"document.body.insertAdjacentHTML('beforeend','<button><mat-icon fonticon=stop></mat-icon></button>')");
        assert_eq!(action(&mut cdp, "probe")["generating"], true);
        assert_eq!(
            eval(&mut cdp, &adapter::script("extract-response.js").unwrap())["hasStop"],
            true
        );
        // Verify real Gemini Web <table-block> DOM extraction and streaming <p> raw-pipe holdback
        eval(
            &mut cdp,
            r#"document.querySelector('message-content').setAttribute('aria-busy', 'true');
            document.querySelector('message-content').innerHTML = '<p>Intro\n| Language | Type system |\n| :---</p>';"#,
        );
        let streaming_p = eval(&mut cdp, &adapter::script("extract-response.js").unwrap());
        assert_eq!(streaming_p["text"], "Intro");
        eval(
            &mut cdp,
            r#"document.querySelector('message-content').setAttribute('aria-busy', 'false');
            document.querySelector('message-content').innerHTML = '<div class="horizontal-scroll-wrapper"><div class="table-block-component"><response-element><table-block><div class="table-block"><div class="table-content"><table data-path-to-node="0"><thead><tr><th><span>Language</span></th><th><span>Type system</span></th></tr></thead><tbody><tr><td><span><b>Rust</b></span></td><td><span><code>Static</code>, strong</span></td></tr></tbody></table></div><div class="table-footer hide-from-message-actions"><button>More options</button></div></div></table-block></response-element></div></div>';"#,
        );
        let extracted_tbl = eval(&mut cdp, &adapter::script("extract-response.js").unwrap());
        assert_eq!(
            extracted_tbl["text"],
            "| Language | Type system |\n| --- | --- |\n| **Rust** | `Static`, strong |"
        );
    }
}

#[test]
#[ignore = "requires a local Chrome CDP endpoint; fixture only, no Google requests"]
fn new_model_four_levels_and_replaced_css_work_through_adapter_only() {
    let port = std::env::var("VOLVOXCODE_TEST_PORT")
        .unwrap_or("9222".into())
        .parse()
        .unwrap();
    let target = browser::create_tab(port, "about:blank").unwrap();
    struct Close(u16, String);
    impl Drop for Close {
        fn drop(&mut self) {
            let _ = browser::close_tab(self.0, &self.1);
        }
    }
    let _close = Close(port, target.id.clone());
    let mut cdp =
        CdpClient::connect(port, &browser::ws_path_from_url(&target.ws_url).unwrap()).unwrap();
    let levels=["Low","Medium","High","Ultra"].iter().map(|label|format!(r#"<gem-menu-item onclick="this.parentElement.querySelectorAll('gem-menu-item').forEach(e=>e.setAttribute('aria-checked','false'));this.setAttribute('aria-checked','true')"><span class="new-title">{label}</span></gem-menu-item>"#)).collect::<String>();
    for controlled in [
        format!(r#"<gem-menu id="thinking">{levels}</gem-menu>"#),
        format!(
            r#"<div id="thinking"><gem-menu hidden><gem-menu-item>Stale option</gem-menu-item></gem-menu><gem-menu>{levels}</gem-menu></div>"#
        ),
    ] {
        let html = format!(
            r#"<!doctype html><html><body>
        <gem-menu data-test-id="gem-mode-menu">
          <gem-menu-item data-mode-id="future-hydrogen"><span class="new-title">Everyday help</span><span class="new-description">4.0 Hydrogen</span></gem-menu-item>
          <gem-menu-item value="effort_menu" aria-controls="thinking"></gem-menu-item>
        </gem-menu>
        {controlled}
        <gem-menu><gem-menu-item value="unrelated">Unrelated menu</gem-menu-item></gem-menu>
        </body></html>"#
        );
        let tree = cdp.call("Page.getFrameTree", json!({})).unwrap();
        cdp.call(
            "Page.setDocumentContent",
            json!({"frameId":tree["frameTree"]["frame"]["id"],"html":html}),
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let bundled = adapter::load("driver.js", None).unwrap();
        std::fs::write(dir.path().join("driver.js"), bundled.as_ref()).unwrap();
        let run = |cdp: &mut CdpClient, args: Value| {
            eval(
                cdp,
                &format!(
                    "({})({args})",
                    adapter::load("driver.js", Some(dir.path())).unwrap()
                ),
            )
        };
        assert_eq!(
            run(&mut cdp, json!({"op":"models"}))[0]["label"],
            "Everyday help"
        );
        // Replace only adapter selectors. Rust and the terminal client are unchanged.
        let changed = bundled
            .replace(".label,.mode-title", ".new-title")
            .replace(".sublabel,.mode-desc", ".new-description")
            .replace("thinking_level", "effort_menu");
        std::fs::write(dir.path().join("driver.js"), changed).unwrap();
        let models = run(&mut cdp, json!({"op":"models"}));
        assert_eq!(models.as_array().unwrap().len(), 1);
        assert_eq!(models[0]["mode_id"], "future-hydrogen");
        assert_eq!(models[0]["label"], "4.0 Hydrogen");
        assert_eq!(models[0]["sublabel"], "Everyday help");
        assert_eq!(
            run(&mut cdp, json!({"op":"thinking_open"}))["available"],
            true
        );
        let levels = run(&mut cdp, json!({"op":"models","thinking":true}));
        assert_eq!(levels.as_array().unwrap().len(), 4);
        assert_eq!(levels[3]["label"], "Ultra");
        assert_eq!(
            run(
                &mut cdp,
                json!({"op":"select","thinking":true,"id":levels[3]["mode_id"]})
            )["ok"],
            true
        );
        assert_eq!(
            run(&mut cdp, json!({"op":"models","thinking":true}))[3]["selected"],
            true
        );
    }
}

#[test]
#[ignore = "requires a local Chrome CDP endpoint; fixture only, no Google requests"]
fn catalog_discovers_each_model_waits_for_levels_and_restores_selection() {
    use std::time::{Duration, Instant};
    use volvoxcode::{
        agent::CancelToken,
        gemini::{ChatSessionMode, GeminiTab},
    };
    let port = std::env::var("VOLVOXCODE_TEST_PORT")
        .unwrap_or("9222".into())
        .parse()
        .unwrap();
    let target = browser::create_tab(port, "about:blank").unwrap();
    struct Close(u16, String);
    impl Drop for Close {
        fn drop(&mut self) {
            let _ = browser::close_tab(self.0, &self.1);
        }
    }
    let _close = Close(port, target.id.clone());
    let mut cdp =
        CdpClient::connect(port, &browser::ws_path_from_url(&target.ws_url).unwrap()).unwrap();
    let html = r#"<!doctype html><html><body>
      <rich-textarea><div contenteditable="true"> </div></rich-textarea>
      <button data-test-id="bard-mode-menu-button">Menu</button>
      <gem-menu data-test-id="gem-mode-menu">
        <gem-menu-item data-mode-id="original" aria-checked="true" onclick="selectModel(this)"><span class="label">Quick</span><span class="sublabel">Original</span></gem-menu-item>
        <gem-menu-item data-mode-id="future-hydrogen" onclick="selectModel(this)"><span class="label">Help</span><span class="sublabel">4.0 Hydrogen</span></gem-menu-item>
        <gem-menu-item value="thinking_level" aria-haspopup="false" aria-expanded="false" onclick="showLevels()">Effort
          <div class="expand-content" id="thinking" hidden></div>
        </gem-menu-item>
      </gem-menu>
      <gem-menu><gem-menu-item value="unrelated">Unrelated menu</gem-menu-item></gem-menu>
      <script>
        let selectedLevel='Low';
        let thinkingClicks=0;
        function selectModel(el) {
          document.querySelectorAll('[data-mode-id]').forEach(e=>e.setAttribute('aria-checked','false'));
          el.setAttribute('aria-checked','true'); selectedLevel='Low';
          document.querySelector('[value="thinking_level"]').setAttribute('aria-expanded','false');
          document.getElementById('thinking').hidden=true;
          document.getElementById('thinking').innerHTML='';
        }
        function showLevels() {
          thinkingClicks++;
          const trigger=document.querySelector('[value="thinking_level"]');
          const menu=document.getElementById('thinking');
          const open=trigger.getAttribute('aria-expanded')!=='true';
          trigger.setAttribute('aria-expanded',String(open)); menu.hidden=!open;
          if(!open)return;
          menu.innerHTML='';
          setTimeout(()=>{
            const future=document.querySelector('[data-mode-id="future-hydrogen"]').getAttribute('aria-checked')==='true';
            for(const label of (future?['Low','Medium','High','Ultra']:['Low','High'])) {
              const item=document.createElement('gem-menu-item');
              item.innerHTML='<span class="label">'+label+'</span>';
              item.setAttribute('role','menuitemradio');
              item.setAttribute('aria-checked',String(selectedLevel===label));
              item.onclick=event=>{event.stopPropagation();selectedLevel=label; menu.querySelectorAll('gem-menu-item').forEach(e=>e.setAttribute('aria-checked','false'));item.setAttribute('aria-checked','true');};
              menu.appendChild(item);
            }
          },75);
        }
      </script>
    </body></html>"#;
    let tree = cdp.call("Page.getFrameTree", json!({})).unwrap();
    cdp.call(
        "Page.setDocumentContent",
        json!({"frameId":tree["frameTree"]["frame"]["id"],"html":html}),
    )
    .unwrap();
    let mut tab = GeminiTab::attach(
        port,
        target,
        ChatSessionMode::Continue,
        CancelToken::new(),
        Instant::now() + Duration::from_secs(15),
        false,
    )
    .unwrap();
    let catalog = tab.model_catalog().unwrap();
    assert_eq!(
        catalog.models.len(),
        2,
        "inline levels must not become models"
    );
    assert_eq!(catalog.model_thinking["original"].len(), 2);
    assert_eq!(catalog.model_thinking["future-hydrogen"].len(), 4);
    assert_eq!(
        eval(
            &mut cdp,
            "document.querySelector('[data-mode-id=original]').getAttribute('aria-checked')"
        ),
        "true"
    );
    tab.select_model("future-hydrogen").unwrap();
    tab.select_thinking("Ultra").unwrap();
    assert_eq!(eval(&mut cdp, "selectedLevel"), "Ultra");
    let clicks = eval(&mut cdp, "thinkingClicks");
    assert_eq!(action(&mut cdp, "thinking_open")["available"], true);
    assert_eq!(
        eval(&mut cdp, "thinkingClicks"),
        clicks,
        "reopening must not collapse an expanded inline menu"
    );
    assert_eq!(action(&mut cdp, "models").as_array().unwrap().len(), 2);
    eval(&mut cdp,"document.querySelectorAll('[data-mode-id]').forEach(e=>e.setAttribute('aria-checked','false'))");
    assert!(tab
        .model_catalog()
        .unwrap_err()
        .contains("selected model is unknown"));
}

#[test]
#[ignore = "requires a local Chrome CDP endpoint; fixture only, no Google requests"]
fn model_menu_reopens_after_escape_finishes_removing_the_previous_menu() {
    use std::time::{Duration, Instant};
    use volvoxcode::{
        agent::CancelToken,
        gemini::{ChatSessionMode, GeminiTab},
    };
    let port = std::env::var("VOLVOXCODE_TEST_PORT")
        .unwrap_or("9222".into())
        .parse()
        .unwrap();
    let target = browser::create_tab(port, "about:blank").unwrap();
    struct Close(u16, String);
    impl Drop for Close {
        fn drop(&mut self) {
            let _ = browser::close_tab(self.0, &self.1);
        }
    }
    let _close = Close(port, target.id.clone());
    let mut cdp =
        CdpClient::connect(port, &browser::ws_path_from_url(&target.ws_url).unwrap()).unwrap();
    let html = r#"<!doctype html><html><body>
      <rich-textarea><div contenteditable="true"></div></rich-textarea>
      <button data-test-id="bard-mode-menu-button" onclick="openMenu()">Menu</button>
      <script>
        let selectedModel='original';
        let menuOpens=0;
        let delayedClosures=0;
        function openMenu() {
          menuOpens++;
          const menu=document.createElement('gem-menu');
          menu.setAttribute('data-test-id','gem-mode-menu');
          menu.style.cssText='display:block;min-height:20px';
          for(const id of ['original','future-model']) {
            const item=document.createElement('gem-menu-item');
            item.setAttribute('data-mode-id',id);
            item.setAttribute('aria-checked',String(selectedModel===id));
            item.innerHTML='<span class="label">'+id+'</span>';
            item.onclick=()=>{
              selectedModel=id;
              menu.querySelectorAll('gem-menu-item').forEach(el=>el.setAttribute('aria-checked',String(el===item)));
            };
            menu.appendChild(item);
          }
          document.body.appendChild(menu);
        }
        document.addEventListener('keydown',event=>{
          if(event.key!=='Escape')return;
          const menu=document.querySelector('gem-menu[data-test-id="gem-mode-menu"]');
          if(!menu)return;
          // The visible shell remains during closing, but usable rows are gone.
          menu.replaceChildren();
          setTimeout(()=>{menu.remove();delayedClosures++;},80);
        });
        openMenu();
      </script>
    </body></html>"#;
    let tree = cdp.call("Page.getFrameTree", json!({})).unwrap();
    cdp.call(
        "Page.setDocumentContent",
        json!({"frameId":tree["frameTree"]["frame"]["id"],"html":html}),
    )
    .unwrap();
    let mut tab = GeminiTab::attach(
        port,
        target,
        ChatSessionMode::Continue,
        CancelToken::new(),
        Instant::now() + Duration::from_secs(15),
        false,
    )
    .unwrap();
    assert_eq!(tab.list_models_and_thinking().unwrap().0.len(), 2);
    tab.select_model("future-model").unwrap();
    let (models, thinking) = tab.list_models_and_thinking().unwrap();
    assert_eq!(models.len(), 2);
    assert!(thinking.is_empty());
    assert!(models
        .iter()
        .any(|model| model.mode_id == "future-model" && model.selected));
    assert!(eval(&mut cdp, "delayedClosures").as_u64().unwrap() >= 2);
    assert_eq!(
        eval(&mut cdp, "menuOpens"),
        3,
        "one reopen per dismissed menu"
    );
}

#[test]
#[ignore = "requires a local Chrome CDP endpoint; fixture only, no Google requests"]
fn attach_files_and_thinking_overlay_tolerate_async_mount_and_shadow_dom() {
    use std::time::{Duration, Instant};
    use volvoxcode::{
        agent::CancelToken,
        gemini::{ChatSessionMode, GeminiTab},
    };
    let port = std::env::var("VOLVOXCODE_TEST_PORT")
        .unwrap_or("9222".into())
        .parse()
        .unwrap();
    let target = browser::create_tab(port, "about:blank").unwrap();
    struct Close(u16, String);
    impl Drop for Close {
        fn drop(&mut self) {
            let _ = browser::close_tab(self.0, &self.1);
        }
    }
    let _close = Close(port, target.id.clone());
    let mut cdp =
        CdpClient::connect(port, &browser::ws_path_from_url(&target.ws_url).unwrap()).unwrap();
    let html = r#"<!doctype html><html><body>
      <rich-textarea><div contenteditable="true"></div></rich-textarea>
      <button data-test-id="bard-mode-menu-button">Menu</button>
      <gem-menu data-test-id="gem-mode-menu">
        <gem-menu-item data-mode-id="pro" aria-checked="true"><span class="label">Pro</span></gem-menu-item>
        <gem-menu-item value="thinking_level" aria-expanded="false" onclick="openThinkingOverlay()">Thinking</gem-menu-item>
      </gem-menu>
      <div class="cdk-overlay-container"></div>
      <button data-test-id="upload-button" aria-expanded="false" onclick="mountShadowInput()">+</button>
      <div id="shadow-host"></div>
      <div id="chips"></div>
      <script>
        function openThinkingOverlay() {
          const trigger = document.querySelector('[value="thinking_level"]');
          trigger.setAttribute('aria-expanded', 'true');
          setTimeout(() => {
            const container = document.querySelector('.cdk-overlay-container');
            const menu = document.createElement('div');
            menu.setAttribute('role', 'menu');
            menu.style.cssText = 'display:block;min-height:20px';
            menu.innerHTML = '<gem-menu-item value="high" aria-checked="true"><span class="label">High</span></gem-menu-item>';
            container.replaceChildren(menu);
          }, 150);
        }
        function mountShadowInput() {
          const btn = document.querySelector('[data-test-id="upload-button"]');
          if (btn.getAttribute('aria-expanded') === 'true') {
            btn.setAttribute('aria-expanded', 'false');
            return;
          }
          btn.setAttribute('aria-expanded', 'true');
          setTimeout(() => {
            const host = document.getElementById('shadow-host');
            const shadow = host.shadowRoot || host.attachShadow({mode: 'open'});
            const input = document.createElement('input');
            input.type = 'file';
            input.onchange = () => {
              const name = input.files?.[0]?.name || '';
              document.getElementById('chips').innerHTML =
                `<div class="file-preview" title="${name}"><span>${name}</span></div>`;
            };
            shadow.replaceChildren(input);
          }, 250);
        }
      </script>
    </body></html>"#;
    let tree = cdp.call("Page.getFrameTree", json!({})).unwrap();
    cdp.call(
        "Page.setDocumentContent",
        json!({"frameId":tree["frameTree"]["frame"]["id"],"html":html}),
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let sample = dir.path().join("sample.txt");
    std::fs::write(&sample, "hello attachment").unwrap();

    let mut tab = GeminiTab::attach(
        port,
        target,
        ChatSessionMode::Continue,
        CancelToken::new(),
        Instant::now() + Duration::from_secs(15),
        false,
    )
    .unwrap();
    let (models, thinking) = tab.list_models_and_thinking().unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(thinking.len(), 1);
    assert_eq!(thinking[0].level, "high");
    tab.attach_files(
        std::slice::from_ref(&sample),
        None::<&mut fn(&volvoxcode::gemini::AttachmentProgress)>,
    )
    .unwrap();
    // Simulate a stale aria-expanded="true" menu with no mounted input; attach_files resets & reopens it.
    eval(
        &mut cdp,
        "document.getElementById('shadow-host').shadowRoot.replaceChildren(); document.getElementById('chips').innerHTML=''; document.querySelector('[data-test-id=upload-button]').setAttribute('aria-expanded','true')",
    );
    tab.attach_files(
        &[sample],
        None::<&mut fn(&volvoxcode::gemini::AttachmentProgress)>,
    )
    .unwrap();
}

#[test]
#[ignore = "requires a local Chrome CDP endpoint; fixture only, no Google requests"]
fn reused_tab_starts_new_chat_and_temp_chat_in_place() {
    use std::time::{Duration, Instant};
    use volvoxcode::agent::CancelToken;
    use volvoxcode::gemini::{ChatSessionMode, GeminiTab};

    let port = std::env::var("VOLVOXCODE_TEST_PORT")
        .unwrap_or("9222".into())
        .parse()
        .unwrap();
    let target = browser::create_tab(port, "about:blank").unwrap();
    struct Close(u16, String);
    impl Drop for Close {
        fn drop(&mut self) {
            let _ = browser::close_tab(self.0, &self.1);
        }
    }
    let _close = Close(port, target.id.clone());
    let mut cdp =
        CdpClient::connect(port, &browser::ws_path_from_url(&target.ws_url).unwrap()).unwrap();
    let html = r#"<!doctype html><html><body>
      <gem-nav-list-item data-test-id="new-chat-button">
        <a href="/app" onclick="event.preventDefault(); startNewChat()">New chat</a>
      </gem-nav-list-item>
      <temp-chat-button>
        <button data-test-id="temp-chat-button" aria-pressed="false" onclick="toggleTemp()">Temp</button>
      </temp-chat-button>
      <button data-test-id="bard-mode-menu-button">Fast</button>
      <rich-textarea><div contenteditable="true">stale draft</div></rich-textarea>
      <div id="responses"><model-response>previous turn</model-response></div>
      <script>
        window.__newChatClicks = 0;
        function startNewChat() {
          window.__newChatClicks += 1;
          setTimeout(() => {
            document.getElementById('responses').innerHTML = '';
            const tc = document.querySelector('[data-test-id="temp-chat-button"]');
            tc.setAttribute('aria-pressed', 'false');
          }, 120);
        }
        function toggleTemp() {
          const tc = document.querySelector('[data-test-id="temp-chat-button"]');
          tc.setAttribute('aria-pressed', tc.getAttribute('aria-pressed') === 'true' ? 'false' : 'true');
        }
      </script>
    </body></html>"#;
    let tree = cdp.call("Page.getFrameTree", json!({})).unwrap();
    cdp.call(
        "Page.setDocumentContent",
        json!({"frameId":tree["frameTree"]["frame"]["id"],"html":html}),
    )
    .unwrap();

    // 1. Reusing dirty tab in NewChat mode clicks new-chat-button in-place and clears old responses.
    let _tab = GeminiTab::attach_reused(
        port,
        target.clone(),
        ChatSessionMode::NewChat,
        CancelToken::new(),
        Instant::now() + Duration::from_secs(10),
        false,
    )
    .unwrap();
    assert_eq!(eval(&mut cdp, "window.__newChatClicks"), json!(1));
    assert_eq!(action(&mut cdp, "probe")["response_count"], json!(0));
    assert_eq!(action(&mut cdp, "probe")["temporary"], json!(false));

    // 2. Reusing again with dirty responses in TempChat resets chat first, then enables temporary mode.
    eval(
        &mut cdp,
        "document.getElementById('responses').innerHTML = '<model-response>turn 2</model-response>'",
    );
    let _temp_tab = GeminiTab::attach_reused(
        port,
        target,
        ChatSessionMode::TempChat,
        CancelToken::new(),
        Instant::now() + Duration::from_secs(10),
        false,
    )
    .unwrap();
    assert_eq!(eval(&mut cdp, "window.__newChatClicks"), json!(2));
    assert_eq!(action(&mut cdp, "probe")["response_count"], json!(0));
    assert_eq!(action(&mut cdp, "probe")["temporary"], json!(true));
}

#[test]
#[ignore = "requires a local Chrome CDP endpoint; synthetic Island DOM fixture only"]
fn island_ui_editor_menus_temp_chat_chips_and_response_contract() {
    use std::time::{Duration, Instant};
    use volvoxcode::{
        agent::CancelToken,
        gemini::{ChatSessionMode, GeminiTab},
    };

    let port = std::env::var("VOLVOXCODE_TEST_PORT")
        .unwrap_or("9222".into())
        .parse()
        .unwrap();
    let target = browser::create_tab(port, "about:blank").unwrap();
    struct Close(u16, String);
    impl Drop for Close {
        fn drop(&mut self) {
            let _ = browser::close_tab(self.0, &self.1);
        }
    }
    let _close = Close(port, target.id.clone());
    let mut cdp =
        CdpClient::connect(port, &browser::ws_path_from_url(&target.ws_url).unwrap()).unwrap();

    let html = r#"<!doctype html><html><body>
      <div data-test-id="side-nav">
        <a data-test-id="new-chat-button" href="/app">New chat</a>
      </div>
      <div data-test-id="chat-container">
        <button data-test-id="temp-chat-button" aria-pressed="false" onclick="toggleTemp()">
          <span aria-hidden="true">gemini_chat_temp</span>
        </button>
        <div id="temp-zero" data-test-id="temporary-chat-zero-state" hidden>Temporary zero state</div>
        <div id="temp-header" data-test-id="temporary-chat-header" hidden>Temporary Chat</div>
        <div id="turns"></div>
        <form onsubmit="return false">
          <ul id="chips" aria-label="Attached files"></ul>
          <div role="textbox" contenteditable="true" data-test-id="prompt-input" data-lexical-editor="true"><p><br></p></div>
          <button type="button" aria-haspopup="menu" aria-expanded="false"><span aria-hidden="true">plus</span></button>
          <button id="mode-btn" type="button" data-test-id="bard-mode-menu-button" aria-haspopup="menu" aria-expanded="false" onclick="toggleModelMenu()">
            <span id="mode-btn-label">Neon</span><span><span aria-hidden="true">keyboard_arrow_down</span></span>
          </button>
          <button id="send-btn" type="submit" data-test-id="send-button" onclick="window.__sent=(window.__sent||0)+1">
            <span aria-hidden="true">arrow_upward</span>
          </button>
          <button id="stop-btn" type="button" data-test-id="stop-button" hidden>
            <span aria-hidden="true">stop</span>
          </button>
        </form>
      </div>
      <!-- Keep-mounted closed Base UI menu must never be mistaken for an open menu -->
      <div id="stale-closed-menu" role="menu" data-closed="" style="opacity:0;pointer-events:none">
        <div role="menuitemradio" data-test-id="bard-mode-option-stale" aria-checked="false"><span>Stale</span></div>
      </div>
      <div id="model-menu" role="menu" aria-labelledby="mode-btn" data-closed="" style="opacity:0;pointer-events:none">
        <div role="menuitemradio" data-test-id="bard-mode-option-8c46e95b1a07cecc" aria-checked="false" onclick="pickModel('8c46e95b1a07cecc','Auto')">
          <div><span aria-hidden="true"></span></div>
          <div><span>Auto</span><span>Adapts to your needs</span></div>
        </div>
        <div role="menuitemradio" data-test-id="bard-mode-option-56fdd199312815e2" aria-checked="false" onclick="pickModel('56fdd199312815e2','Helium')">
          <div><span aria-hidden="true"></span></div>
          <div><div><span>Everyday help</span><span>New</span></div><span>Helium</span></div>
        </div>
        <div role="menuitemradio" data-test-id="bard-mode-option-e6fa609c3fa255c0" aria-checked="true" onclick="pickModel('e6fa609c3fa255c0','Neon')">
          <div><span aria-hidden="true">check_small</span></div>
          <div><span>Deeper analysis</span><span>4 Neon</span></div>
        </div>
        <div id="thinking-trigger" role="menuitem" aria-haspopup="menu" aria-expanded="false" onclick="toggleThinkingMenu()">
          <div><span>Thinking level</span><span id="thinking-cur">Low</span><span aria-hidden="true">keyboard_arrow_right</span></div>
        </div>
      </div>
      <div id="thinking-menu" role="menu" data-closed="" style="opacity:0;pointer-events:none">
        <div role="menuitemradio" aria-checked="true" onclick="pickThinking('Low')">
          <div><span aria-hidden="true">check_small</span></div>
          <div><span>Low</span><span>Fast and efficient</span></div>
        </div>
        <div role="menuitemradio" aria-checked="false" onclick="pickThinking('High')">
          <div><span aria-hidden="true"></span></div>
          <div><span>High</span><span>Extra thorough</span></div>
        </div>
      </div>
      <input type="file">
      <script>
        let currentModel = 'e6fa609c3fa255c0';
        let currentThinking = 'Low';
        function setPopup(el, open) {
          if (open) {
            el.removeAttribute('data-closed');
            el.setAttribute('data-open', '');
            el.style.opacity = '1';
            el.style.pointerEvents = 'auto';
          } else {
            el.removeAttribute('data-open');
            el.setAttribute('data-closed', '');
            el.style.opacity = '0';
            el.style.pointerEvents = 'none';
          }
        }
        function closeMenus() {
          const btn = document.getElementById('mode-btn');
          btn.setAttribute('aria-expanded', 'false');
          btn.removeAttribute('aria-controls');
          const trig = document.getElementById('thinking-trigger');
          trig.setAttribute('aria-expanded', 'false');
          trig.removeAttribute('aria-controls');
          setPopup(document.getElementById('model-menu'), false);
          setPopup(document.getElementById('thinking-menu'), false);
        }
        function toggleModelMenu() {
          const btn = document.getElementById('mode-btn');
          const open = btn.getAttribute('aria-expanded') !== 'true';
          if (open) {
            btn.setAttribute('aria-expanded', 'true');
            btn.setAttribute('aria-controls', 'model-menu');
            setPopup(document.getElementById('model-menu'), true);
          } else {
            closeMenus();
          }
        }
        function toggleThinkingMenu() {
          const trig = document.getElementById('thinking-trigger');
          trig.setAttribute('aria-expanded', 'true');
          trig.setAttribute('aria-controls', 'thinking-menu');
          setPopup(document.getElementById('thinking-menu'), true);
        }
        function pickModel(id, shortName) {
          currentModel = id;
          document.getElementById('mode-btn-label').textContent = shortName;
          document.querySelectorAll('#model-menu [role="menuitemradio"]').forEach(el => {
            el.setAttribute('aria-checked', String(el.getAttribute('data-test-id') === 'bard-mode-option-' + id));
          });
          document.getElementById('thinking-trigger').hidden = (id === '8c46e95b1a07cecc');
          closeMenus();
        }
        function pickThinking(level) {
          currentThinking = level;
          document.getElementById('thinking-cur').textContent = level;
          document.querySelectorAll('#thinking-menu [role="menuitemradio"]').forEach(el => {
            const first = el.querySelectorAll('span:not([aria-hidden="true"])')[0]?.textContent;
            el.setAttribute('aria-checked', String(first === level));
          });
          closeMenus();
        }
        function toggleTemp() {
          const btn = document.querySelector('[data-test-id="temp-chat-button"]');
          const next = btn.getAttribute('aria-pressed') !== 'true';
          btn.setAttribute('aria-pressed', String(next));
          document.getElementById('temp-zero').hidden = !next;
        }
        document.addEventListener('keydown', e => { if (e.key === 'Escape') closeMenus(); });
      </script>
    </body></html>"#;

    let tree = cdp.call("Page.getFrameTree", json!({})).unwrap();
    cdp.call(
        "Page.setDocumentContent",
        json!({"frameId": tree["frameTree"]["frame"]["id"], "html": html}),
    )
    .unwrap();

    // 1. Probe sees Lexical editor, clean model label without icon ligature, and ignores closed Base UI menus.
    let probe = action(&mut cdp, "probe");
    assert_eq!(probe["editor"], json!(true));
    assert_eq!(probe["models"], json!(true));
    assert_eq!(probe["model"], json!("Neon"));
    assert_eq!(probe["model_button"], json!("Neon"));
    assert_eq!(probe["temporary"], json!(false));
    assert_eq!(action(&mut cdp, "overlay_open"), json!(false));
    assert_eq!(action(&mut cdp, "models"), json!([]));

    // 2. Lexical multi-line paragraph text extraction via read_input & Rust verifier.
    eval(
        &mut cdp,
        r#"document.querySelector('[data-test-id="prompt-input"]').innerHTML='<p><span data-lexical-text="true">Line\u00A01\u200B</span></p><p><span data-lexical-text="true">Line 2</span></p>';"#,
    );
    let snapshot = action(&mut cdp, "read_input");
    assert_eq!(snapshot["editor_found"], json!(true));
    let actual = snapshot["text"].as_str().unwrap();
    volvoxcode::human_input::verify_inserted_prompt("Line 1\r\nLine 2", actual, true).unwrap();
    let mismatch = volvoxcode::human_input::verify_inserted_prompt("Line 1\nLine 9", actual, true)
        .unwrap_err();
    assert!(
        mismatch.contains("diff at index 12 [normalized]"),
        "{mismatch}"
    );
    assert!(mismatch.contains("U+0039(57)"), "{mismatch}");
    assert!(mismatch.contains("U+0032(50)"), "{mismatch}");
    eval(
        &mut cdp,
        r#"document.querySelector('[data-test-id="prompt-input"]').innerHTML='<p><br></p>';"#,
    );

    // 3. Base UI model & thinking menu discovery, case-insensitive thinking selection, and catalog scan.
    let mut tab = GeminiTab::attach(
        port,
        target,
        ChatSessionMode::Continue,
        CancelToken::new(),
        Instant::now() + Duration::from_secs(15),
        false,
    )
    .unwrap();
    tab.set_pace(volvoxcode::gemini::HumanPace::Fast);
    let catalog = tab.model_catalog().unwrap();
    assert_eq!(catalog.models.len(), 3);
    assert_eq!(catalog.models[0].mode_id, "8c46e95b1a07cecc");
    assert_eq!(catalog.models[0].label, "Auto");
    assert_eq!(catalog.models[1].mode_id, "56fdd199312815e2");
    assert_eq!(catalog.models[1].label, "Helium");
    assert_eq!(catalog.models[1].sublabel, "Everyday help");
    assert_eq!(catalog.models[2].mode_id, "e6fa609c3fa255c0");
    assert_eq!(catalog.models[2].label, "4 Neon");
    assert_eq!(catalog.models[2].sublabel, "Deeper analysis");
    assert_eq!(catalog.model_thinking["e6fa609c3fa255c0"].len(), 2);
    assert!(catalog.model_thinking["8c46e95b1a07cecc"].is_empty());
    tab.select_thinking("high").unwrap();
    assert_eq!(eval(&mut cdp, "currentThinking"), json!("High"));

    // 4. Temporary chat: active in zero-state and remains active after button disappears post-turn.
    assert_eq!(action(&mut cdp, "temporary")["ok"], json!(true));
    assert_eq!(action(&mut cdp, "probe")["temporary"], json!(true));
    eval(
        &mut cdp,
        r#"document.querySelector('[data-test-id="temp-chat-button"]').remove(); document.getElementById('temp-zero').hidden=true; document.getElementById('temp-header').hidden=false;"#,
    );
    assert_eq!(action(&mut cdp, "probe")["temporary"], json!(true));

    // 5. Island attachment chips: uploading progressbar -> settled filename span + aria_labels
    //    (including middle-truncated filenames where full filename lives in button aria-label).
    eval(
        &mut cdp,
        r#"document.getElementById('chips').innerHTML='<li><div><div><button aria-label="Remove sample.txt"><span aria-hidden="true">close</span></button></div><div role="progressbar"><span aria-hidden="true">progress_activity</span></div></div></li>';"#,
    );
    assert_eq!(
        action(&mut cdp, "chips"),
        json!([{"name": "", "aria_labels": ["Remove sample.txt"], "pending": true, "failed": false}])
    );
    eval(
        &mut cdp,
        r#"document.getElementById('chips').innerHTML='<li><div><div><span>TXT</span></div><div><button aria-label="0-prompt-payload-abcdef0123456789.txt 삭제"><span aria-hidden="true">close</span></button></div><span>0-prompt…3456789.txt</span></div></li>';"#,
    );
    assert_eq!(
        action(&mut cdp, "chips"),
        json!([{"name": "0-prompt…3456789.txt", "aria_labels": ["0-prompt-payload-abcdef0123456789.txt 삭제"], "pending": false, "failed": false}])
    );

    // 6. Island response extraction: thinking -> mid-stream code block (no false action bar) -> settled markdown.
    eval(
        &mut cdp,
        r#"document.getElementById('stop-btn').hidden=false;
           document.getElementById('turns').innerHTML='<section data-test-id="user-query">Hello</section><section data-test-id="model-response" data-turn-status="pending"><div data-testid="chat-thought-card"><div data-testid="chat-turn-thinking" role="status"><span aria-hidden="true">...</span><span>Thinking…</span></div></div></section>';"#,
    );
    let thinking_state = eval(&mut cdp, &adapter::script("extract-response.js").unwrap());
    assert_eq!(thinking_state["respCount"], json!(1));
    assert_eq!(thinking_state["userCount"], json!(1));
    assert_eq!(thinking_state["hasStop"], json!(true));
    assert_eq!(thinking_state["ariaBusy"], json!("true"));
    assert_eq!(thinking_state["hasActionBar"], json!(false));
    assert_eq!(thinking_state["thinking"], json!(true));
    assert_eq!(thinking_state["thinkingText"], json!("Thinking…"));
    assert_eq!(thinking_state["text"], json!(""));

    // Mid-stream turn with interactive JSON tree view & internal copy buttons must not
    // trigger hasActionBar and must extract raw Markdown from the turn React fiber.
    eval(
        &mut cdp,
        r#"document.getElementById('turns').innerHTML='<section data-test-id="user-query">Hello</section><section data-test-id="model-response" data-turn-status="streaming"><div data-model-response-turn-id="r_1"><div data-testid="json-yaml-tree-view"><button data-testid="code-block-header-copy-button"><span aria-hidden="true">content_copy</span></button><div>{tool_calls: [{ … } 3 keys]}</div></div></div></section>';
        document.querySelector('[data-model-response-turn-id="r_1"]')['__reactFiber$test'] = {
            child: {
                memoizedProps: {
                    modelResponse: {
                        textResponse: {
                            text: '```json\n{"tool_calls":[{"tool":"read_file","args":{"path":"a.rs"}}]}\n```\n'
                        }
                    }
                }
            }
        };"#,
    );
    let streaming_state = eval(&mut cdp, &adapter::script("extract-response.js").unwrap());
    assert_eq!(streaming_state["hasActionBar"], json!(false));
    assert_eq!(streaming_state["ariaBusy"], json!("true"));
    assert_eq!(
        streaming_state["text"],
        json!("```json\n{\"tool_calls\":[{\"tool\":\"read_file\",\"args\":{\"path\":\"a.rs\"}}]}\n```")
    );

    // Settled response reads raw Markdown from ancestor turn container fiber (`aboveNotice.props.modelResponse`)
    // regardless of how the DOM renders tables/widgets.
    eval(
        &mut cdp,
        r#"document.getElementById('stop-btn').hidden=true;
           document.getElementById('turns').innerHTML='<section data-test-id="user-query">Hello</section><section data-test-id="model-response" data-turn-status="settled"><div data-model-response-turn-id="r_2"><div>rendered widget</div></div><div data-testid="chat-response-action-bar" role="toolbar"><button data-testid="response-copy-button"><span aria-hidden="true">content_copy</span></button></div></section>';
           document.querySelector('[data-model-response-turn-id="r_2"]')['__reactFiber$test'] = {
               return: {
                   return: {
                       memoizedProps: {
                           aboveNotice: {
                               props: {
                                   modelResponse: {
                                       markdownResponse: '| Key | Value |\n| --- | --- |\n| A | 1 |\n\n```json\n{"ok":true}\n```\n\nDone now.'
                                   }
                               }
                           }
                       }
                   }
               }
           };"#,
    );
    let settled = eval(&mut cdp, &adapter::script("extract-response.js").unwrap());
    assert_eq!(settled["hasStop"], json!(false));
    assert_eq!(settled["ariaBusy"], json!("false"));
    assert_eq!(settled["hasActionBar"], json!(true));
    assert_eq!(settled["modePill"], json!("Neon"));
    assert_eq!(
        settled["text"],
        json!(
            "| Key | Value |\n| --- | --- |\n| A | 1 |\n\n```json\n{\"ok\":true}\n```\n\nDone now."
        )
    );

    // 6a2. Island Relay `useFragment` hook snapshot (`memoizedState.snapshot.data.response.modelResponses`)
    // extracts the selected draft's raw Markdown even when the DOM renders a collapsed JSON tree view.
    eval(
        &mut cdp,
        r#"document.getElementById('turns').innerHTML='<section data-test-id="user-query">Hello</section><section data-test-id="model-response" data-turn-status="settled"><div data-model-response-turn-id="r_relay"><div>JSON{tool_calls: [0: {tool: "find_files"args: { … }1 key}]}</div></div><div data-testid="chat-response-action-bar" role="toolbar"><button data-testid="response-copy-button"><span aria-hidden="true">content_copy</span></button></div></section>';
           document.querySelector('[data-model-response-turn-id="r_relay"]')['__reactFiber$test'] = {
               return: {
                   return: {
                       return: {
                           return: {
                               memoizedState: {
                                   memoizedState: null,
                                   next: {
                                       memoizedState: {
                                           snapshot: {
                                               data: {
                                                   response: {
                                                       selectedResponseId: 'rc_selected',
                                                       modelResponses: [
                                                           {
                                                               responseId: 'rc_other',
                                                               markdownResponse: null,
                                                               textResponse: { text: 'wrong draft' }
                                                           },
                                                           {
                                                               responseId: 'rc_selected',
                                                               markdownResponse: null,
                                                               textResponse: {
                                                                   text: '```json\n{"tool_calls":[{"tool":"find_files","args":{"dir":"src"}}]}\n```'
                                                               }
                                                           }
                                                       ]
                                                   }
                                               }
                                           }
                                       }
                                   }
                               }
                           }
                       }
                   }
               }
           };"#,
    );
    let relay_settled = eval(&mut cdp, &adapter::script("extract-response.js").unwrap());
    assert_eq!(
        relay_settled["text"],
        json!(
            "```json\n{\"tool_calls\":[{\"tool\":\"find_files\",\"args\":{\"dir\":\"src\"}}]}\n```"
        )
    );

    // 6b. DOM fallback: Island per-word <span data-stream-chunk> split inline formatting merges cleanly when no React fiber is present.
    eval(
        &mut cdp,
        r#"document.getElementById('turns').innerHTML='<section data-test-id="model-response" data-turn-status="settled"><div data-model-response-turn-id="r_chunks"><p dir="ltr"><span><span data-stream-chunk="0">네,</span><span data-stream-chunk="1"> <b>굵은</b></span><span data-stream-chunk="2"><b> 글씨</b></span><span data-stream-chunk="3"><b> 연속</b></span><span data-stream-chunk="4"><b> 테스트</b>,</span><span data-stream-chunk="5"> <i>기울임</i></span><span data-stream-chunk="6"><i> 연속</i>과</span><span data-stream-chunk="7"> <a href="https://example.com"><b>링크</b></a></span><span data-stream-chunk="8"><a href="https://example.com"><b> 전체</b></a>.</span></span></p></div><div data-testid="chat-response-action-bar" role="toolbar"></div></section>';"#,
    );
    let merged = eval(&mut cdp, &adapter::script("extract-response.js").unwrap());
    assert_eq!(
        merged["text"],
        json!(
            "네, **굵은 글씨 연속 테스트**, *기울임 연속*과 [**링크 전체**](https://example.com)."
        )
    );

    // 6c. DOM fallback: language-less Island code block omits icon ligatures and falls back to [role="region"][aria-label].
    eval(
        &mut cdp,
        r#"document.getElementById('turns').innerHTML='<section data-test-id="model-response" data-turn-status="settled"><div data-model-response-turn-id="r_plain"><div data-testid="code-block"><div data-suppress-highlight-to-ask=""><div><button data-testid="download-code-button"><span aria-hidden="true">arrow_circle_down</span></button><button data-testid="gem-copy-button"><span aria-hidden="true">content_copy</span></button></div></div><div role="region"><pre><code data-testid="code-content">plain text\n</code></pre></div></div><div data-testid="code-block"><div data-suppress-highlight-to-ask=""><span></span><div><button><span aria-hidden="true">content_copy</span></button></div></div><div role="region" aria-label="Rust"><pre><code data-testid="code-content">fn main() {}\n</code></pre></div></div></div><div data-testid="chat-response-action-bar" role="toolbar"></div></section>';"#,
    );
    let plain_code = eval(&mut cdp, &adapter::script("extract-response.js").unwrap());
    assert_eq!(
        plain_code["text"],
        json!("```\nplain text\n```\n\n```rust\nfn main() {}\n```")
    );

    // 6c2. Island React fiber citations normalize `[cite: 1, 3]` -> `[1, 3]` outside code and append numbered `Sources:` once settled.
    eval(
        &mut cdp,
        r#"document.getElementById('turns').innerHTML='<section data-test-id="model-response" data-turn-status="settled"><div data-model-response-turn-id="r_cite"><div>rendered</div></div><div data-testid="chat-response-action-bar" role="toolbar"></div></section>';
           document.querySelector('[data-model-response-turn-id="r_cite"]')['__reactFiber$test'] = {
               child: {
                   memoizedProps: {
                       modelResponse: {
                           markdownResponse: 'Summary[cite: 1, 3] and `[cite: 2]`\n\n```txt\n[cite: 2]\n```',
                           groundingMetadata: {
                               groundingChunks: [
                                   { web: { title: 'Doc One', uri: 'https://example.com/1' } },
                                   { web: { title: 'Unused Two', uri: 'https://example.com/2' } },
                                   { web: { title: 'Doc Three', uri: 'https://example.com/3' } }
                               ]
                           }
                       }
                   }
               }
           };"#,
    );
    let cited = eval(&mut cdp, &adapter::script("extract-response.js").unwrap());
    assert_eq!(
        cited["text"],
        json!(
            "Summary[1, 3] and `[cite: 2]`\n\n```txt\n[cite: 2]\n```\n\nSources:\n- [1] Doc One - https://example.com/1\n- [3] Doc Three - https://example.com/3"
        )
    );

    // 6c3. Island React fiber citations fall back to DOM citation links when fiber has no source metadata,
    // stripping icon ligatures and ignoring unrelated resource/source-code links.
    eval(
        &mut cdp,
        r#"document.getElementById('turns').innerHTML='<section data-test-id="model-response" data-turn-status="settled"><div data-model-response-turn-id="r_cite_dom"><p>Note[cite: 7]</p><div data-testid="resource-card"><a href="https://example.org/ignored-resource">Ignored</a></div><div data-testid="source-code-viewer"><a href="https://example.org/ignored-code">Code Link</a></div><div data-testid="sources-panel"><a href="https://example.org/ref"><mat-icon>public</mat-icon><span aria-hidden="true">open_in_new</span><span>Example Ref</span></a></div></div><div data-testid="chat-response-action-bar" role="toolbar"></div></section>';
           document.querySelector('[data-model-response-turn-id="r_cite_dom"]')['__reactFiber$test'] = {
               child: {
                   memoizedProps: {
                       modelResponse: {
                           markdownResponse: 'Note[cite: 7]'
                       }
                   }
               }
           };"#,
    );
    let cited_dom = eval(&mut cdp, &adapter::script("extract-response.js").unwrap());
    assert_eq!(
        cited_dom["text"],
        json!("Note[7]\n\nSources:\n- Example Ref - https://example.org/ref")
    );

    // 6c4. Streaming turn must not append `Sources:` yet; 0-based indices, duplicate URLs across
    // uncited/cited indices, and single-line triple-backtick inline code must all resolve cleanly.
    eval(
        &mut cdp,
        r#"document.getElementById('turns').innerHTML='<section data-test-id="model-response" data-turn-status="streaming"><div data-model-response-turn-id="r_cite_stream"><div>streaming</div></div><div data-testid="chat-response-action-bar" role="toolbar"></div></section>';
           document.querySelector('[data-model-response-turn-id="r_cite_stream"]')['__reactFiber$test'] = {
               child: {
                   memoizedProps: {
                       modelResponse: {
                           markdownResponse: '```code```[cite: 3] and `a ``b`[cite: 2]',
                           sources: [
                               { index: 0, title: 'Shared URL First', url: 'https://example.com/shared' },
                               { index: 1, title: 'Second Doc', url: 'https://example.com/second' },
                               { index: 2, title: 'Shared URL Cited', url: 'https://example.com/shared' }
                           ],
                           searchResults: [
                               { title: 'Other Array', url: 'https://example.com/other' }
                           ]
                       }
                   }
               }
           };"#,
    );
    let streaming_cited = eval(&mut cdp, &adapter::script("extract-response.js").unwrap());
    assert_eq!(
        streaming_cited["text"],
        json!("```code```[3] and `a ``b`[2]")
    );

    eval(
        &mut cdp,
        r#"document.querySelector('[data-test-id="model-response"]').setAttribute('data-turn-status', 'settled');"#,
    );
    let settled_cited = eval(&mut cdp, &adapter::script("extract-response.js").unwrap());
    assert_eq!(
        settled_cited["text"],
        json!(
            "```code```[3] and `a ``b`[2]\n\nSources:\n- [2] Second Doc - https://example.com/second\n- [3] Shared URL Cited - https://example.com/shared"
        )
    );

    // 6c5. Same URL cited under multiple indices merges numbers (`[1, 3]`) and group scoring counts unique matched indices.
    eval(
        &mut cdp,
        r#"document.getElementById('turns').innerHTML='<section data-test-id="model-response" data-turn-status="settled"><div data-model-response-turn-id="r_cite_merge"><div>settled</div></div><div data-testid="chat-response-action-bar" role="toolbar"></div></section>';
           document.querySelector('[data-model-response-turn-id="r_cite_merge"]')['__reactFiber$test'] = {
               child: {
                   memoizedProps: {
                       modelResponse: {
                           markdownResponse: 'Fact[cite: 1, 3]',
                           searchResults: [
                               { index: 1, title: 'Dup A', url: 'https://example.com/dup-a' },
                               { index: 1, title: 'Dup B', url: 'https://example.com/dup-b' },
                               { index: 1, title: 'Dup C', url: 'https://example.com/dup-c' }
                           ],
                           sources: [
                               { index: 1, title: 'Pricing Page', url: 'https://example.com/pricing' },
                               { index: 2, title: 'Other Page', url: 'https://example.com/other' },
                               { index: 3, title: 'Pricing Page', url: 'https://example.com/pricing' }
                           ]
                       }
                   }
               }
           };"#,
    );
    let merged_cited = eval(&mut cdp, &adapter::script("extract-response.js").unwrap());
    assert_eq!(
        merged_cited["text"],
        json!("Fact[1, 3]\n\nSources:\n- [1, 3] Pricing Page - https://example.com/pricing")
    );

    // 6d. Folder-only <input type="file" webkitdirectory> must not satisfy uploads_open / probe.uploads.
    eval(
        &mut cdp,
        r#"document.querySelector('input[type="file"]').setAttribute('webkitdirectory', '');"#,
    );
    assert_eq!(action(&mut cdp, "probe")["uploads"], json!(false));
    let upload_rect = eval(
        &mut cdp,
        &format!(
            "({})({})",
            adapter::script("driver.js").unwrap(),
            json!({"op":"target_rect","target":"uploads_open"})
        ),
    );
    assert_eq!(upload_rect["already_open"], Value::Null);
    assert_eq!(upload_rect["ok"], json!(true));
    eval(
        &mut cdp,
        r#"document.querySelector('input[type="file"]').removeAttribute('webkitdirectory');"#,
    );

    // 7. Island generated image extraction: media op returns image URL and image-only response does not leak Edit button text.
    eval(
        &mut cdp,
        r#"document.getElementById('turns').innerHTML='<section data-test-id="user-query">Draw</section><section data-test-id="model-response" data-turn-status="settled"><div data-model-response-turn-id="r_img"><div data-stream-block="assistant_boq_bard_application_ast_ImageGenerationOutput"><div data-testid="image-media-container"><button aria-label="Expand image"><img id="gen-img" src="data:image/svg+xml;utf8,%3Csvg%20xmlns%3D%22http%3A//www.w3.org/2000/svg%22%20width%3D%22256%22%20height%3D%22256%22%3E%3Ccircle%20cx%3D%22128%22%20cy%3D%22128%22%20r%3D%2280%22%20fill%3D%22blue%22/%3E%3C/svg%3E"></button><div><button data-test-id="edit-image-button"><span>Edit</span></button></div></div></div></div><div data-testid="chat-response-action-bar" role="toolbar"><button data-testid="response-thumbs-up-button"><span aria-hidden="true">thumb_up</span></button></div></section>';"#,
    );
    std::thread::sleep(Duration::from_millis(120));
    let media_items = action(&mut cdp, "media");
    assert_eq!(media_items.as_array().unwrap().len(), 1);
    assert!(media_items[0]["url"]
        .as_str()
        .unwrap()
        .starts_with("data:image/svg+xml"));
    let img_state = eval(&mut cdp, &adapter::script("extract-response.js").unwrap());
    assert_eq!(img_state["hasMedia"], json!(true));
    assert_eq!(img_state["mediaReady"], json!(true));
    assert_eq!(img_state["hasActionBar"], json!(true));
    assert_eq!(img_state["text"], json!(""));
}

#[test]
#[ignore = "live Chrome E2E test against Wikipedia and Google"]
fn live_browser_control_searches_wikipedia_and_probes_google() {
    let temp = tempfile::tempdir().unwrap();
    let prev_home = std::env::var_os("VOLVOXCODE_HOME");
    std::env::set_var("VOLVOXCODE_HOME", temp.path());

    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    struct BrowserGuard(u16, Option<std::ffi::OsString>);
    impl Drop for BrowserGuard {
        fn drop(&mut self) {
            let _ = browser::close_browser_port(self.0);
            if let Some(prev) = &self.1 {
                std::env::set_var("VOLVOXCODE_HOME", prev);
            } else {
                std::env::remove_var("VOLVOXCODE_HOME");
            }
        }
    }
    let _guard = BrowserGuard(port, prev_home);

    let browser_profile = volvoxcode::domain::AccountBrowser::external(
        port,
        temp.path().join("profiles/live-test"),
        None,
    );
    let account = volvoxcode::domain::Account {
        id: "live-test".into(),
        provider: "gemini-web".into(),
        state: "ready".into(),
        identity: None,
        label: None,
        browser: Some(browser_profile.clone()),
        api_key_env: None,
        user_field: None,
        header_names: Vec::new(),
        credentials_configured: false,
    };
    let registry = volvoxcode::browser_control::BrowserControlRegistry::default();
    let call = |args: Value| {
        let mut args = args;
        args["timeout_ms"] = json!(60000);
        let request =
            volvoxcode::browser_control::request(&args, &account.id, "live-test").unwrap();
        registry.execute(
            &browser_profile,
            &account,
            &request,
            volvoxcode::agent::CancelToken::new(),
        )
    };
    let opened =
        call(json!({"action":"open","url":"https://en.wikipedia.org/wiki/Main_Page"})).unwrap();
    let tab = opened.active_tab_id;
    assert!(opened.page.unwrap().url.contains("wikipedia.org"));
    call(json!({"action":"fill","target":{"css":"input[name=search]"},"text":"Rust (programming language)"})).unwrap();
    let searched = call(json!({"action":"press","key":"Enter"}))
        .unwrap()
        .page
        .unwrap();
    assert!(searched.url.contains("Rust") || searched.title.contains("Rust"));
    let scrolled = call(json!({"action":"scroll","y":600}))
        .unwrap()
        .page
        .unwrap();
    assert!(!scrolled.text.is_empty());
    let link = scrolled
        .elements
        .iter()
        .find(|el| {
            let Some(path) = el.href.split("/wiki/").nth(1) else {
                return false;
            };
            el.tag == "a"
                && !path.is_empty()
                && !path.contains(':')
                && !path.contains("Main_Page")
                && !path.contains("Rust_(programming_language)")
        })
        .expect("navigable wiki link");
    let clicked = call(json!({"action":"click","target":{"ref":link.ref_id}}))
        .unwrap()
        .page
        .unwrap();
    assert_ne!(clicked.url, searched.url);
    let listed = call(json!({"action":"tabs"})).unwrap();
    assert_eq!(listed.tabs.len(), 1);
    assert_eq!(listed.active_tab_id, tab);
    let closed = call(json!({"action":"close"})).unwrap();
    assert!(closed.tabs.is_empty());
    if let Ok(google) = call(json!({"action":"open","url":"https://www.google.com/"})) {
        println!(
            "[GOOGLE PAGE] {}",
            volvoxcode::browser_control::format_response(&google)
        );
        if call(json!({"action":"fill","target":{"css":"textarea[name=q], input[name=q]"},"text":"volvoxcode rust"})).is_ok() {
            println!("[GOOGLE SEARCH] {:?}", call(json!({"action":"press","key":"Enter"})));
        }
    }
    call(json!({"action":"reset"})).unwrap();
}
