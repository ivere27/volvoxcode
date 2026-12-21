//! Destructive-adapter fixtures run in about:blank, never on an account website.
use serde_json::{json, Value};
use volvoxcode::{adapter, browser_host as browser, cdp::CdpClient};

struct Page {
    port: u16,
    target: String,
    cdp: CdpClient,
}
impl Page {
    fn new() -> Self {
        let port = std::env::var("VOLVOXCODE_TEST_PORT")
            .unwrap_or_else(|_| "9222".into())
            .parse()
            .unwrap();
        let target = browser::create_tab(port, "about:blank").unwrap();
        let cdp =
            CdpClient::connect(port, &browser::ws_path_from_url(&target.ws_url).unwrap()).unwrap();
        Self {
            port,
            target: target.id,
            cdp,
        }
    }
    fn eval(&mut self, expression: &str) -> Value {
        let r = self
            .cdp
            .call(
                "Runtime.evaluate",
                json!({"expression":expression,"returnByValue":true}),
            )
            .unwrap();
        assert!(r.get("exceptionDetails").is_none(), "{r}");
        r["result"]["value"].clone()
    }
    fn fixture(&mut self, html: &str) {
        let tree = self.cdp.call("Page.getFrameTree", json!({})).unwrap();
        self.cdp.call("Page.setDocumentContent", json!({"frameId":tree["frameTree"]["frame"]["id"],"html":format!("<!doctype html><html><body>{html}</body></html>")})).unwrap();
        self.eval("delete window.__volvoxcodeChatDeletion; delete window.__volvoxcodeChatLookup; delete window.__volvoxcodeChatRetry; window.fixtureLocation={href:'https://gemini.google.com/app/target'}; window.actions=[];");
    }
    fn step(&mut self) -> Value {
        self.delete_step("https://gemini.google.com/app/target")
    }
    fn delete_step(&mut self, url: &str) -> Value {
        self.eval(&format!(
            "((location)=>({})({{url:{}}}))(window.fixtureLocation)",
            adapter::script("delete-conversation.js").unwrap(),
            json!(url)
        ))
    }
    fn history_step(&mut self) -> Value {
        self.eval(&format!(
            "((location)=>({})({{scroll:false}}))(window.fixtureLocation)",
            adapter::script("list-conversations.js").unwrap()
        ))
    }
    fn provider_delete_step(&mut self, provider: &str, url: &str) -> Value {
        self.eval(&format!(
            "((location)=>({})({}))(window.fixtureLocation)",
            adapter::script_for(provider, "delete-conversation.js").unwrap(),
            json!({"url":url})
        ))
    }
}
impl Drop for Page {
    fn drop(&mut self) {
        let _ = browser::close_tab(self.port, &self.target);
    }
}

const FIXTURE: &str = r#"
<button data-test-id="delete-button" onclick="actions.push('unrelated')">Global</button>
<div role="dialog" id="old-dialog"><button class="confirm-button" onclick="actions.push('old-dialog')">Old</button></div>
<conversations-list data-test-id="all-conversations">
<div data-test-id="conversation" id="other"><a href="https://gemini.google.com/app/other">Other</a><button data-test-id="actions-menu-button" onclick="actions.push('other')">...</button></div>
<div data-test-id="conversation" id="target"><a href="https://gemini.google.com/app/target">Target</a><button data-test-id="actions-menu-button" aria-controls="menu" onclick="actions.push('target-menu');document.getElementById('menu').hidden=false">...</button></div>
</conversations-list>
<div role="menu" id="hidden-menu" hidden><button data-test-id="delete-button" onclick="actions.push('hidden')">Hidden</button></div>
<div role="menu" id="menu" hidden><button data-test-id="delete-button" onclick="actions.push('target-delete');document.getElementById('confirm').hidden=false;this.parentElement.hidden=true"><span data-cds-part="paint" class="bg-fill-danger"></span>Unspecified</button></div>
<div role="dialog" id="confirm" hidden><button class="confirm-button" onclick="actions.push('target-confirm');this.parentElement.hidden=true;document.getElementById('target').remove();fixtureLocation.href='https://gemini.google.com/app'">Delete</button></div>
"#;

#[test]
#[ignore = "requires local Chrome CDP; synthetic fixtures only"]
fn deletion_is_scoped_to_exact_url_menu_and_new_confirmation() {
    let mut page = Page::new();
    page.fixture(FIXTURE);
    assert_eq!(page.step()["state"], "waiting");
    assert_eq!(page.step()["state"], "waiting");
    assert_eq!(page.step()["state"], "waiting");
    assert_eq!(page.step()["state"], "waiting");
    assert_eq!(
        page.eval("actions"),
        json!(["target-menu", "target-delete", "target-confirm"])
    );
    assert_eq!(page.eval("!!document.getElementById('other')"), true);
    page.eval("window.__volvoxcodeChatDeletion.absentSince=Date.now()-1600");
    assert_eq!(page.step()["state"], "deleted");
}

#[test]
#[ignore = "requires local Chrome CDP; synthetic fixtures only"]
fn missing_chat_account_switch_and_unknown_dialog_do_not_delete() {
    let mut page = Page::new();
    page.fixture(FIXTURE);
    page.eval("fixtureLocation.href='https://www.google.com/sorry/index'");
    assert_eq!(page.step()["state"], "verification_required");
    assert_eq!(page.eval("actions"), json!([]));
    page.fixture(FIXTURE);
    page.eval("fixtureLocation.href='about:blank'");
    assert_eq!(page.step()["state"], "waiting");
    assert_eq!(page.eval("actions"), json!([]));
    page.fixture(FIXTURE);
    page.eval("document.getElementById('target').remove()");
    assert_eq!(page.step()["state"], "waiting");
    assert_eq!(page.eval("actions"), json!([]));
    page.fixture(FIXTURE);
    page.eval("fixtureLocation.href='https://gemini.google.com/app/target?authuser=1'");
    assert_eq!(page.step()["state"], "error");
    assert_eq!(page.eval("actions"), json!([]));
    page.fixture(FIXTURE);
    page.step();
    page.step();
    page.eval("document.querySelector('#confirm button').className='unknown'");
    assert_eq!(page.step()["state"], "error");
    assert_eq!(
        page.eval("actions"),
        json!(["target-menu", "target-delete"])
    );
    assert_eq!(page.eval("!!document.getElementById('target')"), true);
    page.fixture(FIXTURE);
    page.step();
    page.eval("fixtureLocation.href='https://gemini.google.com/app/other'");
    assert_eq!(page.step()["state"], "error");
    assert_eq!(page.eval("actions"), json!(["target-menu"]));
}

#[test]
#[ignore = "requires local Chrome CDP; synthetic fixtures only"]
fn current_web_confirmation_uses_action_identity_without_localized_labels() {
    let mut page = Page::new();
    page.fixture(FIXTURE);
    page.eval(r#"document.getElementById('confirm').innerHTML = '<message-dialog><gem-button><button onclick="actions.push(\'cancel\')">Cancel</button></gem-button><gem-button cdkfocusinitial><button jslog="186009;track:generic_click" onclick="actions.push(\'target-confirm\');document.getElementById(\'target\').remove();document.getElementById(\'confirm\').hidden=true">Delete</button></gem-button></message-dialog>'"#);
    page.step();
    page.step();
    page.step();
    page.step();
    assert_eq!(
        page.eval("actions"),
        json!(["target-menu", "target-delete", "target-confirm"])
    );
    page.eval("window.__volvoxcodeChatDeletion.absentSince=Date.now()-1600");
    assert_eq!(page.step()["state"], "deleted");
}

#[test]
#[ignore = "requires local Chrome CDP; synthetic fixtures only"]
fn history_verification_is_not_empty_history_and_hidden_challenges_are_ignored() {
    let mut page = Page::new();
    page.fixture("<conversations-list data-test-id='all-conversations'></conversations-list>");
    page.eval("fixtureLocation.href='https://www.google.com/sorry/index'");
    assert_eq!(page.history_step()["state"], "verification_required");
    for path in [
        "https://www.google.com/recaptcha/api2/bframe",
        "https://accounts.google.com/challenge/fixture",
    ] {
        page.fixture("<conversations-list data-test-id='all-conversations'></conversations-list><iframe id='challenge' srcdoc='fixture'></iframe>");
        // Change only the DOM attribute used by the adapter; no network request
        // is issued because srcdoc supplies this synthetic iframe's content.
        page.eval(&format!(
            "document.getElementById('challenge').setAttribute('src',{})",
            json!(path)
        ));
        assert_eq!(page.history_step()["state"], "verification_required");
        page.eval("document.getElementById('challenge').hidden=true");
        assert_eq!(page.history_step()["state"], "ready");
    }
    assert_eq!(page.eval("actions"), json!([]));
}

#[test]
#[ignore = "requires local Chrome CDP; synthetic fixtures only"]
fn home_page_missing_row_and_u_prefix_match_only_the_recorded_account() {
    let mut page = Page::new();
    page.fixture(FIXTURE);
    page.eval("fixtureLocation.href='https://gemini.google.com/u/0/app/target'");
    page.step();
    page.step();
    page.step();
    page.step();
    page.eval("window.__volvoxcodeChatDeletion.absentSince=Date.now()-1600");
    assert_eq!(
        page.step()["state"],
        "deleted",
        "/u/0/app/<id> matches recorded /app/<id>"
    );

    page.fixture(FIXTURE);
    page.eval("fixtureLocation.href='https://gemini.google.com/app'");
    page.eval("document.getElementById('target').remove()");
    let first = page.step();
    assert_eq!(first["state"], "waiting");
    assert_eq!(first["step"], "exact conversation link in sidebar");
    page.eval("window.__volvoxcodeChatLookup.bottomSince = Date.now() - 3100");
    assert_eq!(page.step()["state"], "missing_on_page");

    page.fixture(FIXTURE);
    page.eval("fixtureLocation.href='https://gemini.google.com/u/1/app/target'");
    assert_eq!(page.step()["state"], "error");
    assert_eq!(page.eval("actions"), json!([]));
}

#[test]
#[ignore = "requires local Chrome CDP; synthetic fixtures only"]
fn successive_sidebar_deletions_reuse_one_document_without_navigation() {
    let mut page = Page::new();
    page.fixture(FIXTURE);
    page.eval("fixtureLocation.href='https://gemini.google.com/app'; window.documentMarker={}; window.originalDocument=document;");
    for id in ["target", "second"] {
        if id == "second" {
            page.eval(r#"document.querySelector('conversations-list').insertAdjacentHTML('beforeend',
              '<div data-test-id="conversation" id="second"><a href="/app/second">Second</a><button data-test-id="actions-menu-button" aria-controls="menu" onclick="actions.push(\'second-menu\');document.getElementById(\'menu\').hidden=false">...</button></div>');
              document.querySelector('#confirm button').onclick=()=>{actions.push('second-confirm');document.getElementById('second').remove();document.getElementById('confirm').hidden=true;};"#);
        }
        let url = format!("https://gemini.google.com/app/{id}");
        for _ in 0..4 {
            assert_eq!(page.delete_step(&url)["state"], "waiting");
        }
        page.eval("window.__volvoxcodeChatDeletion.absentSince=Date.now()-1600");
        assert_eq!(page.delete_step(&url)["state"], "deleted");
        assert_eq!(
            page.eval("document===originalDocument && !!documentMarker"),
            true
        );
        assert_eq!(
            page.eval("fixtureLocation.href"),
            "https://gemini.google.com/app"
        );
    }
    assert_eq!(
        page.eval("actions"),
        json!([
            "target-menu",
            "target-delete",
            "target-confirm",
            "second-menu",
            "target-delete",
            "second-confirm"
        ])
    );
    assert_eq!(page.eval("!!document.getElementById('other')"), true);
}

#[test]
#[ignore = "requires local Chrome CDP; synthetic fixtures only"]
fn deletion_searches_virtualized_sidebar_from_top_before_claiming_missing() {
    let mut page = Page::new();
    page.fixture(FIXTURE);
    page.eval(r#"fixtureLocation.href='https://gemini.google.com/app';
        const list=document.querySelector('conversations-list');
        list.style='display:block;height:1000px';
        const scroll=document.createElement('infinite-scroller');
        scroll.style='display:block;overflow:auto;height:100px';
        list.before(scroll); scroll.append(list); scroll.scrollTop=900;
        const row=document.getElementById('target'); row.remove();
        scroll.addEventListener('scroll',()=>{if(scroll.scrollTop < 100 && !row.isConnected)list.prepend(row);});"#);
    assert_eq!(page.step()["state"], "waiting");
    assert_eq!(
        page.eval("document.querySelector('infinite-scroller').scrollTop"),
        0
    );
    assert_eq!(page.step()["step"], "conversation actions menu");
    assert_eq!(page.eval("actions"), json!(["target-menu"]));
}

#[test]
#[ignore = "requires local Chrome CDP; synthetic fixtures only"]
fn provider_deletions_scope_actions_and_do_not_wait_on_success_toasts() {
    for (provider, origin, path) in [
        ("claude-web", "https://claude.ai", "/chat/"),
        ("chatgpt-web", "https://chatgpt.com", "/c/"),
    ] {
        let mut page = Page::new();
        let url = format!("{origin}{path}11111111-1111-1111-1111-111111111111");
        page.fixture(&format!(r#"
          <div role="dialog"><button onclick="actions.push('unrelated')">Old dialog</button></div>
          <div id="target"><a href="{url}">Test</a><button aria-haspopup="menu" data-row-action data-testid="history-item-options" aria-label="Unspecified" aria-controls="menu" onclick="actions.push('menu');document.getElementById('menu').hidden=false">Actions</button></div>
          <div><a href="{origin}{path}22222222-2222-2222-2222-222222222222">Other</a><button aria-haspopup="menu" data-row-action data-testid="history-item-options" aria-label="Unspecified" onclick="actions.push('wrong-chat')">Other actions</button></div>
          <div id="menu" role="menu" hidden><button role="menuitem" data-testid="delete-chat-trigger" class="text-danger" onclick="actions.push('delete');this.parentElement.hidden=true;document.getElementById('confirm').hidden=false">Delete</button></div>
          <div id="confirm" role="alertdialog" hidden><button data-cds="Button" onclick="actions.push('cancel')">Cancel</button><button type="submit" data-cds="Button" onclick="actions.push('confirm');this.parentElement.hidden=true;document.getElementById('target').remove();document.getElementById('toast').hidden=false"><span data-cds-part="paint" class="bg-fill-danger"></span>Unspecified</button></div>
          <div id="toast" role="dialog" hidden>Session deleted</div>
        "#));
        page.eval(&format!(
            "window.fixtureLocation=new URL({})",
            json!(origin.to_owned() + "/")
        ));
        for _ in 0..4 {
            assert_eq!(
                page.provider_delete_step(provider, &url)["state"],
                "waiting",
                "{provider}"
            );
        }
        page.eval("window.__volvoxcodeChatDeletion.absentSince=Date.now()-1600");
        assert_eq!(
            page.provider_delete_step(provider, &url)["state"],
            "deleted"
        );
        assert_eq!(page.eval("actions"), json!(["menu", "delete", "confirm"]));
        assert_eq!(page.eval("document.getElementById('toast').hidden"), false);
    }
}

#[test]
#[ignore = "requires local Chrome CDP; synthetic fixtures only"]
fn provider_delete_requires_one_identifiable_confirmation_button() {
    for (provider, origin, path) in [
        ("claude-web", "https://claude.ai", "/chat/"),
        ("chatgpt-web", "https://chatgpt.com", "/c/"),
    ] {
        for ambiguous in [false, true] {
            let mut page = Page::new();
            let url = format!("{origin}{path}11111111-1111-1111-1111-111111111111");
            page.fixture(&format!(r#"
              <div><a href="{url}">Test</a><button aria-haspopup="menu" data-row-action command="toggle-popover" aria-controls="menu" onclick="document.getElementById('menu').hidden=false">Unspecified</button></div>
              <div id="menu" role="menu" hidden><button data-testid="delete-chat-trigger" role="menuitem" class="text-danger" onclick="actions.push('delete');this.parentElement.hidden=true;document.getElementById('confirm').hidden=false">Unspecified</button></div>
              <div id="confirm" role="alertdialog" hidden>
                <button type="button" data-cds="Button" onclick="actions.push('cancel')">Cancel</button>
                <button id="confirm-button" type="submit" data-cds="Button" onclick="actions.push('confirm')"><span data-cds-part="paint" class="bg-fill-danger"></span>Delete</button>
              </div>
            "#));
            page.eval(&format!("fixtureLocation=new URL({})", json!(origin)));
            if ambiguous {
                page.eval(
                    "const b=document.getElementById('confirm-button');b.after(b.cloneNode(true))",
                );
            } else {
                page.eval("const b=document.getElementById('confirm-button');b.type='button';b.querySelector('span').remove()");
            }
            page.provider_delete_step(provider, &url);
            page.provider_delete_step(provider, &url);
            assert_eq!(
                page.provider_delete_step(provider, &url)["state"],
                "error",
                "{provider}, ambiguous={ambiguous}"
            );
            assert_eq!(page.eval("actions"), json!(["delete"]));
        }
    }
}

#[test]
#[ignore = "requires local Chrome CDP; synthetic fixtures only"]
fn provider_archived_chats_use_the_current_chat_title_menu() {
    for (provider, origin, path) in [
        ("claude-web", "https://claude.ai", "/chat/"),
        ("chatgpt-web", "https://chatgpt.com", "/c/"),
    ] {
        let mut page = Page::new();
        let url = format!("{origin}{path}11111111-1111-1111-1111-111111111111");
        page.fixture(r#"
      <header><div data-testid="session-title-split"><button id="radix-title" class="text-conversation-title" aria-haspopup="menu" aria-controls="menu" onclick="actions.push('menu');document.getElementById('menu').hidden=false" onpointerdown="actions.push('menu');document.getElementById('menu').hidden=false">Test title</button></div></header>
      <button aria-haspopup="menu" aria-label="More actions" onclick="actions.push('wrong-menu')">Response actions</button>
      <div id="menu" role="menu" hidden><button role="menuitem" data-testid="delete-session-trigger" class="text-danger" onclick="actions.push('delete');this.parentElement.hidden=true;document.getElementById('confirm').hidden=false">Delete</button></div>
      <div id="confirm" role="dialog" hidden><button type="submit" data-cds="Button" onclick="actions.push('confirm');this.parentElement.hidden=true"><span data-cds-part="paint" class="bg-fill-danger"></span>Unspecified</button></div>
    "#);
        page.eval(&format!(
            "fixtureLocation=new URL({})",
            json!(format!(
                "{origin}{path}22222222-2222-2222-2222-222222222222"
            ))
        ));
        assert_eq!(
            page.provider_delete_step(provider, &url)["step"],
            "exact conversation row"
        );
        assert_eq!(page.eval("actions"), json!([]));
        page.eval(&format!("fixtureLocation=new URL({})", json!(url)));
        for _ in 0..4 {
            assert_eq!(
                page.provider_delete_step(provider, &url)["state"],
                "waiting"
            );
        }
        page.eval("window.__volvoxcodeChatDeletion.absentSince=Date.now()-1600");
        assert_eq!(
            page.provider_delete_step(provider, &url)["state"],
            "deleted"
        );
        assert_eq!(page.eval("actions"), json!(["menu", "delete", "confirm"]));
    }
}

#[test]
#[ignore = "requires local Chrome CDP; synthetic fixtures only"]
fn provider_delete_recovers_when_hydration_replaces_the_menu_button() {
    for (provider, origin, path) in [
        ("claude-web", "https://claude.ai", "/chat/"),
        ("chatgpt-web", "https://chatgpt.com", "/c/"),
    ] {
        let mut page = Page::new();
        let url = format!("{origin}{path}11111111-1111-1111-1111-111111111111");
        page.fixture(&format!(r#"
          <div id="target"><a href="{url}">Test</a><button id="trigger" aria-haspopup="menu" data-row-action data-testid="history-item-options" aria-label="Unspecified" aria-controls="menu">Actions</button></div>
          <div id="menu" role="menu" hidden><button role="menuitem" data-testid="delete-chat-trigger" class="text-danger" onclick="actions.push('delete');this.parentElement.hidden=true;document.getElementById('confirm').hidden=false">Delete</button></div>
          <div id="confirm" role="alertdialog" hidden><button type="submit" data-cds="Button" onclick="actions.push('confirm');this.parentElement.hidden=true;document.getElementById('target').remove()"><span data-cds-part="paint" class="bg-fill-danger"></span>Unspecified</button></div>
        "#));
        page.eval(&format!("fixtureLocation=new URL({})", json!(origin)));
        page.eval(r#"document.getElementById('trigger').onclick=function(){
            const replacement=this.cloneNode(true);
            replacement.onclick=()=>{actions.push('menu');document.getElementById('menu').hidden=false;};
            this.replaceWith(replacement);
        };window.originalDocument=document;"#);
        assert_eq!(
            page.provider_delete_step(provider, &url)["step"],
            "conversation actions menu"
        );
        assert_eq!(
            page.provider_delete_step(provider, &url)["step"],
            "conversation actions button replaced"
        );
        assert_eq!(page.eval("actions"), json!([]));
        for _ in 0..4 {
            assert_eq!(
                page.provider_delete_step(provider, &url)["state"],
                "waiting"
            );
        }
        page.eval("window.__volvoxcodeChatDeletion.absentSince=Date.now()-1600");
        assert_eq!(
            page.provider_delete_step(provider, &url)["state"],
            "deleted"
        );
        assert_eq!(page.eval("actions"), json!(["menu", "delete", "confirm"]));
        assert_eq!(page.eval("document===originalDocument"), true);
    }
}

#[test]
#[ignore = "requires local Chrome CDP; synthetic fixtures only"]
fn provider_delete_never_skips_a_delayed_confirmation_or_accepts_other_origins() {
    for (provider, origin, path) in [
        ("claude-web", "https://claude.ai", "/chat/"),
        ("chatgpt-web", "https://chatgpt.com", "/c/"),
    ] {
        let mut page = Page::new();
        let url = format!("{origin}{path}11111111-1111-1111-1111-111111111111");
        page.fixture(&format!(r#"<div id="target"><a href="{url}">Test</a><button aria-haspopup="menu" data-row-action data-testid="history-item-options" aria-label="Unspecified" aria-controls="menu" onclick="document.getElementById('menu').hidden=false">Actions</button></div>
          <div id="menu" role="menu" hidden><button role="menuitem" data-testid="delete-chat-trigger" class="text-danger" onclick="actions.push('delete');this.parentElement.hidden=true;document.getElementById('target').remove()"><span data-cds-part="paint" class="bg-fill-danger"></span>Unspecified</button></div>"#));
        page.eval(&format!(
            "window.fixtureLocation=new URL({})",
            json!(origin.to_owned() + "/")
        ));
        assert_eq!(
            page.provider_delete_step(
                provider,
                "https://example.com/c/11111111-1111-1111-1111-111111111111"
            )["state"],
            "error"
        );
        page.provider_delete_step(provider, &url);
        page.provider_delete_step(provider, &url);
        page.eval("window.__volvoxcodeChatDeletion.absentSince=Date.now()-10000");
        assert_eq!(
            page.provider_delete_step(provider, &url)["step"],
            "delete confirmation"
        );
        assert_eq!(page.eval("actions"), json!(["delete"]));
    }
}

#[test]
#[ignore = "requires local Chrome CDP; synthetic fixtures only"]
fn gemini_home_without_sidebar_opens_only_the_exact_search_result() {
    let mut page = Page::new();
    page.fixture(r#"<button aria-label="Search chats" onclick="actions.push('search');document.getElementById('search').hidden=false">Search</button>
      <div role="dialog" id="search" hidden><input type="search"><a href="https://gemini.google.com/app/other" onclick="event.preventDefault();actions.push('wrong')">Other</a><a href="https://gemini.google.com/app/target" onclick="event.preventDefault();actions.push('target');this.parentElement.hidden=true">Target</a></div>"#);
    page.eval("fixtureLocation.href='https://gemini.google.com/app'");
    assert_eq!(page.step()["step"], "opening conversation search");
    assert_eq!(
        page.step()["step"],
        "opening exact conversation from search"
    );
    assert_eq!(page.eval("actions"), json!(["search", "target"]));
}

#[test]
#[ignore = "requires local Chrome CDP; synthetic Island DOM fixture only"]
fn island_sidebar_deletion_ignores_closed_base_ui_menus_and_scopes_to_exact_row() {
    let mut page = Page::new();
    page.fixture(r#"
      <div data-test-id="side-nav">
        <div style="overflow-y:auto;height:120px">
          <div data-test-id="conversation" id="other">
            <a href="/app/other">Other</a>
            <button data-test-id="actions-menu-button" onclick="actions.push('other')">more_vert</button>
          </div>
          <div data-test-id="conversation" id="target">
            <a href="/app/target">Target</a>
            <button data-test-id="actions-menu-button" onclick="actions.push('target-menu'); const m=document.getElementById('active-menu'); m.removeAttribute('data-closed'); m.setAttribute('data-open',''); m.style.opacity='1'; m.style.pointerEvents='auto';">more_vert</button>
          </div>
        </div>
      </div>
      <!-- Stale keep-mounted Base UI menu left closed in DOM -->
      <div role="menu" id="stale-menu" data-closed="" style="opacity:0;pointer-events:none">
        <div role="menuitem" data-test-id="delete-button" onclick="actions.push('wrong-stale-delete')">Delete</div>
      </div>
      <div role="menu" id="active-menu" data-closed="" style="opacity:0;pointer-events:none">
        <div role="menuitem" data-test-id="delete-button" onclick="actions.push('target-delete'); this.parentElement.setAttribute('data-closed',''); this.parentElement.style.opacity='0'; document.getElementById('confirm').hidden=false;">Delete</div>
      </div>
      <div role="dialog" id="confirm" hidden>
        <button data-test-id="confirm-button" onclick="actions.push('target-confirm'); this.parentElement.hidden=true; document.getElementById('target').remove();">Delete</button>
      </div>
    "#);
    page.eval("fixtureLocation.href='https://gemini.google.com/app'");
    for _ in 0..4 {
        assert_eq!(page.step()["state"], "waiting");
    }
    assert_eq!(
        page.eval("actions"),
        json!(["target-menu", "target-delete", "target-confirm"])
    );
    assert_eq!(page.eval("!!document.getElementById('other')"), true);
    page.eval("window.__volvoxcodeChatDeletion.absentSince=Date.now()-1600");
    assert_eq!(page.step()["state"], "deleted");
}

#[test]
#[ignore = "requires local Chrome CDP; synthetic fixtures only"]
fn claude_delete_ignores_coachmark_and_unrelated_popover_dialogs() {
    let mut page = Page::new();
    let url = "https://claude.ai/chat/11111111-1111-1111-1111-111111111111";
    page.fixture(&format!(r#"
      <div id="target"><a href="{url}">Test</a><button aria-haspopup="menu" data-row-action aria-controls="menu" onclick="actions.push('menu');document.getElementById('menu').hidden=false">Actions</button></div>
      <div id="menu" role="menu" hidden><button role="menuitem" data-testid="delete-chat-trigger" onclick="actions.push('delete');this.parentElement.hidden=true;document.getElementById('coachmark').hidden=false">Delete</button></div>
      <div id="coachmark" role="dialog" data-cds="CoachMark" data-ef-coachmark="" hidden><button data-cds="Button" onclick="actions.push('coachmark-close')">Close</button></div>
      <div id="promo" role="dialog" hidden><button data-cds="Button" onclick="actions.push('promo-close')">Dismiss</button></div>
      <div id="confirm" role="alertdialog" data-cds="ConfirmationDialog" hidden>
        <button data-cds="Button" onclick="actions.push('cancel')">Cancel</button>
        <button data-cds="Button" onclick="actions.push('confirm');this.parentElement.hidden=true;document.getElementById('target').remove()"><span data-cds-part="paint" class="bg-fill-danger"></span>Delete</button>
      </div>
    "#));
    page.eval("window.fixtureLocation=new URL('https://claude.ai/new')");
    assert_eq!(
        page.provider_delete_step("claude-web", url)["step"],
        "conversation actions menu"
    );
    assert_eq!(
        page.provider_delete_step("claude-web", url)["step"],
        "delete confirmation"
    );
    // CoachMark appears before the confirmation dialog mounts: must keep waiting, not error.
    assert_eq!(
        page.provider_delete_step("claude-web", url)["step"],
        "delete confirmation"
    );
    // An unrelated popover dialog appears one tick before the real confirmation dialog: must keep waiting.
    page.eval("document.getElementById('promo').hidden=false;");
    assert_eq!(
        page.provider_delete_step("claude-web", url)["step"],
        "delete confirmation"
    );
    // Real confirmation dialog mounts alongside the unrelated popover dialog.
    page.eval("document.getElementById('confirm').hidden=false;");
    assert_eq!(
        page.provider_delete_step("claude-web", url)["step"],
        "confirmed deletion"
    );
    assert_eq!(page.eval("actions"), json!(["menu", "delete", "confirm"]));
    assert_eq!(
        page.provider_delete_step("claude-web", url)["state"],
        "waiting"
    );
    page.eval("window.__volvoxcodeChatDeletion.absentSince=Date.now()-1600");
    assert_eq!(
        page.provider_delete_step("claude-web", url)["state"],
        "deleted"
    );
}

#[test]
#[ignore = "requires local Chrome CDP; synthetic fixtures only"]
fn gem_icon_button_wrapper_clicks_inner_menu_trigger_and_scopes_mat_menu_panel() {
    let mut page = Page::new();
    page.fixture(r#"
      <div role="menu" aria-label="Upload options">
        <button role="menuitem" onclick="actions.push('wrong-upload-menu')">Upload</button>
      </div>
      <div data-test-id="side-nav">
        <gem-nav-list-item data-test-id="conversation" data-conversation-id="c_other">
          <a href="/app/other">Other</a>
          <gem-icon-button data-test-id="actions-menu-button" onclick="actions.push('other-host')">
            <button class="mat-mdc-menu-trigger" style="pointer-events:none" onclick="actions.push('other-button')">more_vert</button>
          </gem-icon-button>
        </gem-nav-list-item>
        <gem-nav-list-item data-test-id="conversation" data-conversation-id="c_target">
          <a href="/app/target">Target</a>
          <gem-icon-button data-test-id="actions-menu-button" onclick="if (event.target === this) actions.push('wrong-host-click')">
            <button class="mat-mdc-menu-trigger" style="pointer-events:none" onclick="actions.push('target-menu'); this.setAttribute('aria-controls','mat-menu-panel-7'); this.setAttribute('aria-expanded','true'); document.getElementById('mat-menu-panel-7').hidden=false;">more_vert</button>
          </gem-icon-button>
        </gem-nav-list-item>
      </div>
      <div role="menu" id="mat-menu-panel-7" hidden>
        <button data-test-id="delete-button" onclick="actions.push('target-delete'); this.parentElement.hidden=true; document.getElementById('confirm').hidden=false;">Delete</button>
      </div>
      <div role="dialog" id="confirm" hidden>
        <button data-test-id="confirm-button" onclick="actions.push('target-confirm'); this.parentElement.hidden=true; document.querySelector('[data-conversation-id=c_target]').remove();">Delete</button>
      </div>
    "#);
    page.eval("fixtureLocation.href='https://gemini.google.com/app'");
    for _ in 0..4 {
        assert_eq!(page.step()["state"], "waiting");
    }
    assert_eq!(
        page.eval("actions"),
        json!(["target-menu", "target-delete", "target-confirm"])
    );
    assert_eq!(
        page.eval("!!document.querySelector('[data-conversation-id=c_other]')"),
        true
    );
    page.eval("window.__volvoxcodeChatDeletion.absentSince=Date.now()-1600");
    assert_eq!(page.step()["state"], "deleted");
}

#[test]
#[ignore = "requires local Chrome CDP; synthetic fixtures only"]
fn variant_matrix_deletes_only_exact_row_for_island_angular_lm_and_legacy() {
    let cases = [
        (
            "island",
            "div",
            "button",
            None,
            1usize,
            r#"
              <div data-test-id="side-nav">
                <div data-test-id="conversation" id="other">
                  <a href="/app/other">Other chat secret</a>
                  <button data-test-id="actions-menu-button" onclick="actions.push('other')">more_vert</button>
                </div>
                <div data-test-id="conversation" id="target">
                  <a href="/app/target">Secret target title</a>
                  <button data-test-id="actions-menu-button" onclick="actions.push('target-menu'); const m=document.getElementById('island-menu'); m.removeAttribute('data-closed'); m.setAttribute('data-open',''); m.style.opacity='1';">more_vert</button>
                </div>
              </div>
              <div role="menu" id="stale-menu" data-closed="" style="opacity:0">
                <div role="menuitem" data-test-id="delete-button" onclick="actions.push('wrong-stale')">Delete</div>
              </div>
              <div role="menu" id="island-menu" data-closed="" style="opacity:0">
                <div role="menuitem" data-test-id="delete-button" onclick="actions.push('target-delete'); this.parentElement.setAttribute('data-closed',''); this.parentElement.style.opacity='0'; document.getElementById('confirm').hidden=false;">Delete</div>
              </div>
              <div role="dialog" id="confirm" hidden>
                <button data-test-id="confirm-button" onclick="actions.push('target-confirm'); this.parentElement.hidden=true; document.getElementById('target').remove();">Delete</button>
              </div>
            "#,
        ),
        (
            "angular-lm",
            "gem-nav-list-item",
            "button",
            Some("mat-menu-panel-9"),
            2usize,
            r#"
              <div role="menu" aria-label="Upload options">
                <button role="menuitem" onclick="actions.push('wrong-upload')">Upload</button>
              </div>
              <div theme="lm" class="lm-enabled" data-test-id="side-nav">
                <gem-nav-list-item data-test-id="conversation" data-conversation-id="c_other">
                  <a href="/app/other">Other chat secret</a>
                  <gem-icon-button data-test-id="actions-menu-button" onclick="actions.push('other')">
                    <button class="mat-mdc-menu-trigger" style="pointer-events:none">more_vert</button>
                  </gem-icon-button>
                </gem-nav-list-item>
                <gem-nav-list-item data-test-id="conversation" data-conversation-id="c_target">
                  <a href="/app/target">Secret target title</a>
                  <gem-icon-button data-test-id="actions-menu-button" onclick="if (event.target === this) actions.push('wrong-host')">
                    <button class="mat-mdc-menu-trigger" style="pointer-events:none" onclick="actions.push('target-menu'); this.setAttribute('aria-controls','mat-menu-panel-9'); this.setAttribute('aria-expanded','true'); document.getElementById('mat-menu-panel-9').hidden=false;">more_vert</button>
                  </gem-icon-button>
                </gem-nav-list-item>
              </div>
              <div role="menu" id="mat-menu-panel-9" hidden>
                <button data-test-id="delete-button" onclick="actions.push('target-delete'); this.parentElement.hidden=true; document.getElementById('confirm').hidden=false;">Delete</button>
              </div>
              <div role="dialog" id="confirm" hidden>
                <button data-test-id="confirm-button" onclick="actions.push('target-confirm'); this.parentElement.hidden=true; document.querySelector('[data-conversation-id=c_target]').remove();">Delete</button>
              </div>
            "#,
        ),
        (
            "angular-legacy",
            "div",
            "button",
            Some("legacy-menu"),
            1usize,
            r#"
              <conversations-list data-test-id="all-conversations">
                <div data-test-id="conversation" id="other">
                  <a href="/app/other">Other chat secret</a>
                  <button data-test-id="actions-menu-button" onclick="actions.push('other')">...</button>
                </div>
                <div data-test-id="conversation" id="target">
                  <a href="/app/target">Secret target title</a>
                  <button data-test-id="actions-menu-button" aria-controls="legacy-menu" onclick="actions.push('target-menu'); document.getElementById('legacy-menu').hidden=false;">...</button>
                </div>
              </conversations-list>
              <div role="menu" id="legacy-menu" hidden>
                <button data-test-id="delete-button" onclick="actions.push('target-delete'); this.parentElement.hidden=true; document.getElementById('confirm').hidden=false;">Delete</button>
              </div>
              <div role="dialog" id="confirm" hidden>
                <button class="confirm-button" onclick="actions.push('target-confirm'); this.parentElement.hidden=true; document.getElementById('target').remove();">Delete</button>
              </div>
            "#,
        ),
    ];

    let mut page = Page::new();
    for (variant, row_tag, trigger_tag, aria_controls, menus_on_open, html) in cases {
        page.fixture(html);
        page.eval("fixtureLocation.href='https://gemini.google.com/app'");
        let s1 = page.step();
        assert_eq!(s1["state"], "waiting", "{variant}");
        assert_eq!(s1["diag"]["variant"], variant);
        assert_eq!(s1["diag"]["rowTag"], row_tag, "{variant}");
        assert_eq!(s1["diag"]["triggerTag"], trigger_tag, "{variant}");
        assert_eq!(s1["diag"]["triggerConnected"], true, "{variant}");
        assert!(s1["diag"]["innerWidth"].is_number(), "{variant}");
        assert_eq!(s1["diag"]["hasMobileRow"], false, "{variant}");
        assert_eq!(s1["diag"]["visibleMenusCount"], menus_on_open, "{variant}");
        if let Some(panel_id) = aria_controls {
            assert_eq!(s1["diag"]["ariaControls"], panel_id, "{variant}");
        }
        assert!(!s1.to_string().contains("Secret target title"), "{variant}");
        assert!(!s1.to_string().contains("Other chat secret"), "{variant}");

        for _ in 0..3 {
            let step = page.step();
            assert_eq!(step["state"], "waiting", "{variant}");
            assert!(
                !step.to_string().contains("Secret target title"),
                "{variant}"
            );
        }
        assert_eq!(
            page.eval("actions"),
            json!(["target-menu", "target-delete", "target-confirm"]),
            "{variant}"
        );
        page.eval("window.__volvoxcodeChatDeletion.absentSince=Date.now()-1600");
        assert_eq!(page.step()["state"], "deleted", "{variant}");
        assert_eq!(
            page.eval("!!document.querySelector('a[href=\"/app/other\"]')"),
            true,
            "{variant}"
        );
    }
}

#[test]
#[ignore = "requires local Chrome CDP; synthetic fixtures only"]
fn row_actions_trigger_prefers_priority_order_over_dom_order() {
    let mut page = Page::new();
    page.fixture(r#"
      <conversations-list data-test-id="all-conversations">
        <div data-test-id="conversation" id="target">
          <a href="/app/target">Target</a>
          <button class="conversation-menu-button" onclick="actions.push('legacy-dom-first')">legacy</button>
          <div data-test-id="actions-menu-button" onclick="if (event.target === this) actions.push('wrong-wrapper')">
            <button aria-controls="menu" onclick="actions.push('priority-inner'); document.getElementById('menu').hidden=false;">more</button>
          </div>
        </div>
      </conversations-list>
      <div role="menu" id="menu" hidden>
        <button data-test-id="delete-button" onclick="actions.push('target-delete'); this.parentElement.hidden=true; document.getElementById('confirm').hidden=false;">Delete</button>
      </div>
      <div role="dialog" id="confirm" hidden>
        <button class="confirm-button" onclick="actions.push('target-confirm'); this.parentElement.hidden=true; document.getElementById('target').remove();">Delete</button>
      </div>
    "#);
    for _ in 0..4 {
        assert_eq!(page.step()["state"], "waiting");
    }
    assert_eq!(
        page.eval("actions"),
        json!(["priority-inner", "target-delete", "target-confirm"])
    );
}

#[test]
#[ignore = "requires local Chrome CDP; synthetic fixtures only"]
fn angular_lm_mobile_empty_rows_report_diagnostics_without_clicking_wrong_row() {
    let mut page = Page::new();
    page.fixture(r#"
      <div role="menu" aria-label="Upload options">
        <button role="menuitem" onclick="actions.push('wrong-upload')">Upload</button>
      </div>
      <div theme="lm" class="lm-enabled" data-test-id="side-nav">
        <gem-nav-list-item class="is-mobile" data-test-id="conversation" data-conversation-id="c_target"></gem-nav-list-item>
      </div>
    "#);
    page.eval("fixtureLocation.href='https://gemini.google.com/app'");
    let first = page.step();
    assert_eq!(first["state"], "waiting");
    assert_eq!(first["step"], "exact conversation link in sidebar");
    assert_eq!(first["diag"]["variant"], "angular-lm");
    assert_eq!(first["diag"]["hasMobileRow"], true);
    assert_eq!(first["diag"]["rowCount"], 1);
    assert_eq!(first["diag"]["matchingRowCount"], 0);
    assert_eq!(page.eval("actions"), json!([]));

    page.eval("window.__volvoxcodeChatLookup.bottomSince = Date.now() - 3100");
    let missing = page.step();
    assert_eq!(missing["state"], "missing_on_page");
    assert_eq!(missing["diag"]["variant"], "angular-lm");
    assert_eq!(missing["diag"]["hasMobileRow"], true);
    assert_eq!(page.eval("actions"), json!([]));
}

#[test]
#[ignore = "requires local Chrome CDP; synthetic fixtures only"]
fn detached_trigger_in_menu_phase_recovers_safely_and_caps_retries() {
    let mut page = Page::new();
    page.fixture(r#"
      <div theme="lm" class="lm-enabled" data-test-id="side-nav">
        <gem-nav-list-item data-test-id="conversation" data-conversation-id="c_target">
          <a href="/app/target">Target</a>
          <gem-icon-button data-test-id="actions-menu-button">
            <button id="t1" class="mat-mdc-menu-trigger" style="pointer-events:none">more_vert</button>
          </gem-icon-button>
        </gem-nav-list-item>
      </div>
      <div role="menu" id="mat-menu-panel-3" hidden>
        <button data-test-id="delete-button" onclick="actions.push('target-delete'); this.parentElement.hidden=true; document.getElementById('confirm').hidden=false;">Delete</button>
      </div>
      <div role="dialog" id="confirm" hidden>
        <button data-test-id="confirm-button" onclick="actions.push('target-confirm'); this.parentElement.hidden=true; document.querySelector('[data-conversation-id=c_target]').remove();">Delete</button>
      </div>
    "#);
    page.eval(
        r#"
      fixtureLocation.href='https://gemini.google.com/app';
      document.getElementById('t1').onclick = function() {
        const next = this.cloneNode(true);
        next.id = 't2';
        next.onclick = function() {
          actions.push('target-menu');
          this.setAttribute('aria-controls', 'mat-menu-panel-3');
          document.getElementById('mat-menu-panel-3').hidden = false;
        };
        this.replaceWith(next);
      };
    "#,
    );
    assert_eq!(page.step()["step"], "conversation actions menu");
    let recovered = page.step();
    assert_eq!(recovered["state"], "waiting");
    assert_eq!(recovered["step"], "conversation actions button replaced");
    assert_eq!(recovered["diag"]["triggerConnected"], false);
    assert_eq!(recovered["diag"]["triggerRetries"], 1);
    assert_eq!(page.eval("actions"), json!([]));
    for _ in 0..4 {
        assert_eq!(page.step()["state"], "waiting");
    }
    assert_eq!(
        page.eval("actions"),
        json!(["target-menu", "target-delete", "target-confirm"])
    );
    page.eval("window.__volvoxcodeChatDeletion.absentSince=Date.now()-1600");
    assert_eq!(page.step()["state"], "deleted");

    // Repeatedly detaching trigger fails closed after MAX_TRIGGER_RETRIES (3).
    page.fixture(
        r#"
      <div theme="lm" class="lm-enabled" data-test-id="side-nav">
        <gem-nav-list-item data-test-id="conversation" data-conversation-id="c_target">
          <a href="/app/target">Target</a>
          <gem-icon-button data-test-id="actions-menu-button">
            <button id="loop-btn" class="mat-mdc-menu-trigger">more_vert</button>
          </gem-icon-button>
        </gem-nav-list-item>
      </div>
    "#,
    );
    page.eval(
        r#"
      fixtureLocation.href='https://gemini.google.com/app';
      window.detachLoop = function() {
        const next = this.cloneNode(true);
        next.onclick = window.detachLoop;
        this.replaceWith(next);
      };
      document.getElementById('loop-btn').onclick = window.detachLoop;
    "#,
    );
    for attempt in 1..=3 {
        assert_eq!(page.step()["step"], "conversation actions menu");
        let step = page.step();
        if attempt < 3 {
            assert_eq!(step["state"], "waiting");
            assert_eq!(step["step"], "conversation actions button replaced");
            assert_eq!(step["diag"]["triggerRetries"], attempt);
            assert_eq!(step["diag"]["triggerConnected"], false);
        } else {
            assert_eq!(step["state"], "error");
            assert_eq!(step["diag"]["triggerRetries"], 3);
            assert_eq!(step["diag"]["triggerConnected"], false);
            assert_eq!(step["diag"]["variant"], "angular-lm");
        }
    }
    assert_eq!(page.eval("actions"), json!([]));
}

#[test]
#[ignore = "requires local Chrome CDP; synthetic fixtures only"]
fn angular_lm_confirm_wrapper_normalizes_single_button_and_fails_closed_on_ambiguity() {
    let mut page = Page::new();
    page.fixture(r#"
      <div theme="lm" class="lm-enabled" data-test-id="side-nav">
        <gem-nav-list-item data-test-id="conversation" data-conversation-id="c_target">
          <a href="/app/target">Sensitive chat name</a>
          <gem-icon-button data-test-id="actions-menu-button">
            <button class="mat-mdc-menu-trigger" onclick="actions.push('target-menu'); this.setAttribute('aria-controls','mat-menu-panel-5'); document.getElementById('mat-menu-panel-5').hidden=false;">more_vert</button>
          </gem-icon-button>
        </gem-nav-list-item>
      </div>
      <div role="menu" id="mat-menu-panel-5" hidden>
        <button data-test-id="delete-button" onclick="actions.push('target-delete'); this.parentElement.hidden=true; document.getElementById('confirm').hidden=false;">Delete</button>
      </div>
      <div role="dialog" id="confirm" hidden>
        <p>Delete Sensitive chat name?</p>
        <gem-button data-test-id="confirm-button" style="display:contents">
          <button onclick="actions.push('target-confirm'); document.getElementById('confirm').hidden=true; document.querySelector('[data-conversation-id=c_target]').remove();">Confirm</button>
        </gem-button>
      </div>
    "#);
    page.eval("fixtureLocation.href='https://gemini.google.com/app'");
    for _ in 0..4 {
        assert_eq!(page.step()["state"], "waiting");
    }
    assert_eq!(
        page.eval("actions"),
        json!(["target-menu", "target-delete", "target-confirm"])
    );
    page.eval("window.__volvoxcodeChatDeletion.absentSince=Date.now()-1600");
    assert_eq!(page.step()["state"], "deleted");

    // Multi-button wrapper under confirm-button must fail closed with sanitized diagnostics.
    page.fixture(r#"
      <div theme="lm" class="lm-enabled" data-test-id="side-nav">
        <gem-nav-list-item data-test-id="conversation" data-conversation-id="c_target">
          <a href="/app/target">Sensitive chat name</a>
          <gem-icon-button data-test-id="actions-menu-button">
            <button class="mat-mdc-menu-trigger" onclick="actions.push('target-menu'); this.setAttribute('aria-controls','mat-menu-panel-5'); document.getElementById('mat-menu-panel-5').hidden=false;">more_vert</button>
          </gem-icon-button>
        </gem-nav-list-item>
      </div>
      <div role="menu" id="mat-menu-panel-5" hidden>
        <button data-test-id="delete-button" onclick="actions.push('target-delete'); this.parentElement.hidden=true; document.getElementById('confirm').hidden=false;">Delete</button>
      </div>
      <div role="dialog" id="confirm" hidden>
        <p>Delete Sensitive chat name?</p>
        <div data-test-id="confirm-button">
          <button onclick="actions.push('wrong-cancel')">Cancel</button>
          <button onclick="actions.push('wrong-confirm')">Confirm</button>
        </div>
      </div>
    "#);
    page.eval("fixtureLocation.href='https://gemini.google.com/app'");
    assert_eq!(page.step()["state"], "waiting");
    assert_eq!(page.step()["state"], "waiting");
    let err = page.step();
    assert_eq!(err["state"], "error");
    assert_eq!(err["diag"]["variant"], "angular-lm");
    assert_eq!(err["diag"]["visibleDialogsCount"], 1);
    assert_eq!(err["diag"]["dialogTag"], "div");
    assert_eq!(err["diag"]["confirmCandidateCount"], 2);
    assert!(!err.to_string().contains("Sensitive chat name"));
    assert_eq!(
        page.eval("actions"),
        json!(["target-menu", "target-delete"])
    );
}
