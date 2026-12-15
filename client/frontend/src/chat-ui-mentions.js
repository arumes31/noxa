import { roleMentionLabel } from "./role-mentions.js";
import { memberTarget } from "./member-target.js";
import { V } from "./chat-ui.js";

// ---------------------------------------------------------------------------
// Mentions (105/106)
// ---------------------------------------------------------------------------

// MENTION_ALL_FORMS are the mass-mention keywords. @channel is listed with
// @here/@everyone because it reaches every member of the scope exactly like
// they do, so the same gate applies to all three.
const MENTION_ALL_FORMS = ["channel", "here", "everyone"];

// The server evaluates the role capability when the message is sent. The
// completer stays discoverable because snapshots intentionally do not expose
// the caller's full effective capability set.
function canMentionAll() {
    return true;
}

function reEscape(s) {
    return s.replace(/[.*+?^${}()|[\]\\-]/g, "\\$&");
}

// mentionRe builds the token matcher for my own nickname plus the mass forms.
// It is anchored on a non-word character so "@dan" does not fire on
// "@daniela", which is exactly the substring bug the server side has (105).
function mentionRe() {
    const nick = V().state.myNickname || "";
    const alts = MENTION_ALL_FORMS.slice();
    if (nick) alts.unshift(reEscape(nick));
    return new RegExp("@(" + alts.join("|") + ")(?![\\w-])", "gi");
}

// mentionsMe reports whether a body mentions me. History entries carry no
// mentions list (the server resolves mentions only for the live broadcast),
// so a replayed message is matched locally instead of losing its highlight
// (106). A mass form counts here even if the sender turned out to lack the
// permission — the server dropped it from the live event, and this is only a
// local accent.
function mentionsMe(text) {
    if (!text) return false;
    return mentionRe().test(text);
}

// markMentions wraps @tokens in the rendered body. It walks text nodes only,
// so it can never introduce markup into user text.
// The member alternation can hold thousands of names: compile it once per
// member list and nickname, not once per rendered message.
let mentionTokenCache = { key: null, re: null };
function mentionTokenRe() {
    const members = V().state.clients || [];
    const names = [...new Set(members.map(c => c.nickname).filter(Boolean))].sort((a, b) => b.length - a.length);
    const base = mentionRe().source;
    const key = base + "\n" + names.join("\n");
    if (mentionTokenCache.key !== key) {
        const memberPattern = names.length ? "|@(?:" + names.map(reEscape).join("|") + ")(?![\\w-])" : "";
        mentionTokenCache = { key, re: new RegExp(base + "|<@&([1-9][0-9]{0,18})>" + memberPattern, "gi") };
    }
    return mentionTokenCache.re;
}

function markMentions(container) {
    const members = V().state.clients || [];
    const re = mentionTokenRe();
    const walker = document.createTreeWalker(container, NodeFilter.SHOW_TEXT);
    const nodes = [];
    while (walker.nextNode()) nodes.push(walker.currentNode);
    while (nodes.length) {
        const node = nodes.shift();
        if (node.parentNode?.closest?.("a, .md-code, .md-pre, .mention-tok")) continue;
        re.lastIndex = 0;
        const hit = re.exec(node.nodeValue);
        if (!hit) continue;
        const token = node.splitText(hit.index);
        const tail = token.splitText(hit[0].length);
        const span = document.createElement("span");
        span.className = "mention-tok";
        span.textContent = hit[2] ? roleMentionLabel(V().state.clients, hit[2]) : token.nodeValue;
        if (hit[2]) span.title = token.nodeValue;
        else if (!MENTION_ALL_FORMS.some(name => `@${name}`.toLocaleLowerCase() === token.nodeValue.toLocaleLowerCase())) {
            const matches = members.filter(c => `@${c.nickname}`.toLocaleLowerCase() === token.nodeValue.toLocaleLowerCase());
            if (matches.length === 1) memberTarget(span, matches[0].unique_id, matches[0].nickname);
        }
        token.parentNode.replaceChild(span, token);
        nodes.unshift(tail); // a body can mention more than one name
    }
}

export { MENTION_ALL_FORMS, canMentionAll, mentionsMe, markMentions };
