-- Gemini Translate plugin for Rencord (Vencord Translate UI + Gemini API + Google fallback)
-- Add via: Settings -> Rencord Plugins -> + Add Plugin

local LANG_CODES = {
    ["Detect language"] = "auto",
    ["English"] = "en",
    ["Vietnamese"] = "vi",
    ["Korean"] = "ko",
    ["Japanese"] = "ja",
    ["Chinese"] = "zh-CN",
}

local function url_encode(str)
    if not str then return "" end
    str = str:gsub("\n", "\r\n")
    str = str:gsub("([^%w %-%_%.%~])", function(c)
        return string.format("%%%02X", string.byte(c))
    end)
    return str:gsub(" ", "+")
end

local function protect_tokens(text)
    local tokens = {}
    local function stash(m)
        tokens[#tokens + 1] = m
        return "__EMO_" .. (#tokens - 1) .. "__"
    end
    local out = text:gsub("<a?:[%w_]+:%d+>", stash)
    out = out:gsub("<@[!&]?%d+>", stash)
    out = out:gsub("<#%d+>", stash)
    out = out:gsub("[:=;]%-[()/%\\pPdDoOvV3D]+", stash)
    out = out:gsub("[:=;][()/%\\pPdDoOvV3D]+", stash)
    out = out:gsub("%f[%w][xX][dD]%f[%W]", stash)
    out = out:gsub("%^%^", stash)
    out = out:gsub("@@", stash)
    return out, tokens
end

local function restore_tokens(text, tokens)
    return (text:gsub("__EMO_(%d+)__", function(idx)
        return tokens[tonumber(idx) + 1] or ""
    end))
end

local function google_fallback(text, from_lang, to_lang)
    local sl = LANG_CODES[from_lang] or "auto"
    local tl = LANG_CODES[to_lang] or "en"
    local protected, tokens = protect_tokens(text)
    local url = "https://clients5.google.com/translate_a/t?client=dict-chrome-ex&sl="
        .. sl .. "&tl=" .. tl .. "&q=" .. url_encode(protected)
    local status, body = rc.http_get(url, { ["User-Agent"] = "Mozilla/5.0" })
    if status < 200 or status >= 300 then
        rc.log("GeminiTranslate Google fallback HTTP " .. tostring(status) .. ": " .. tostring(body))
        return nil
    end
    local ok, data = pcall(rc.json_decode, body)
    if not ok or type(data) ~= "table" then
        return nil
    end
    local out = nil
    if type(data[1]) == "table" and type(data[1][1]) == "string" then
        out = data[1][1]
    elseif type(data[1]) == "string" then
        out = data[1]
    end
    if not out or out == "" then
        return nil
    end
    return restore_tokens(out, tokens)
end

local function clean_output(res, orig)
    res = res:gsub("^[Tt]ranslation:%s*", ""):gsub("^[Tt]ranslated [Tt]ext:%s*", ""):match("^%s*(.-)%s*$")
    if res:find(" / ", 1, true) then
        local best = ""
        for part in (res .. " / "):gmatch("(.-) / ") do
            if #part > #best then
                best = part
            end
        end
        if best ~= "" then
            res = best:match("^%s*(.-)%s*$")
        end
    end
    local deduped = {}
    for line in res:gmatch("[^\r\n]+") do
        local trimmed = line:match("^%s*(.-)%s*$")
        if trimmed ~= "" and (#deduped == 0 or deduped[#deduped]:lower() ~= trimmed:lower()) then
            deduped[#deduped + 1] = trimmed
        end
    end
    res = table.concat(deduped, "\n")
    if not orig:find("[%?]") then
        res = res:gsub("[%?]+$", ""):match("^%s*(.-)%s*$")
    end
    if not orig:find("[!]") then
        res = res:gsub("[!]+$", ""):match("^%s*(.-)%s*$")
    end
    if not orig:find("[%.]") then
        res = res:gsub("[%.]+$", ""):match("^%s*(.-)%s*$")
    end
    return res
end

local function translate_text(text, from_lang, target_lang, settings, ctx_str)
    local stripped = text:gsub("<a?:[%w_]+:%d+>", ""):gsub("<@[!&]?%d+>", ""):gsub("<#%d+>", ""):match("^%s*(.-)%s*$")
    if stripped == "" then
        return text
    end

    local api_key = (settings.geminiApiKey or ""):match("^%s*(.-)%s*$")
    if api_key == "" then
        return google_fallback(text, from_lang, target_lang)
    end

    local protected, tokens = protect_tokens(text)
    local ctx_block = ""
    if ctx_str and ctx_str ~= "" then
        ctx_block = "=== CONTEXT (DO NOT TRANSLATE) ===\n" .. ctx_str .. "\n================================\n\n"
    end

    local prompt = table.concat({
        "You are an expert native chat translator. Your ONLY job is to translate the input message into " .. target_lang .. ".",
        "",
        "STRICT REQUIREMENTS:",
        "1. The output MUST be 100% in " .. target_lang .. ". NEVER output in the source language. NEVER paraphrase or rewrite in the source language.",
        "2. Sound authentic and natural for real online chat in " .. target_lang .. ":",
        "   - For Korean: use natural casual 반말 (e.g. '괜찮아', '맞을래', '알빠노' / '누가 신경써').",
        "   - For English: use natural conversational English with clear subjects and standard contractions ('I want to...', 'It's fine', 'don't').",
        "   - For Vietnamese: use natural conversational Vietnamese chat.",
        "3. Nuance over literal translation: Never translate word-for-word idioms. Express the exact human intent, tone, and humor.",
        "4. PUNCTUATION RULE: Do NOT add question marks (?), exclamation marks (!), or trailing periods (.) unless the original input message explicitly has them. Mirror the input's casual punctuation.",
        "5. NEVER invent or add any emojis or icons." .. (#tokens > 0 and " Keep any placeholder tokens like __EMO_... exactly in place." or ""),
        "6. Translate the ENTIRE message completely from start to finish without cutting off or omitting any sections.",
        "7. Output ONLY the raw translated text in " .. target_lang .. ", no notes, no duplicate lines.",
        "",
        ctx_block .. ">>> TEXT TO TRANSLATE:",
        protected,
    }, "\n")

    local model = (settings.model or ""):match("^%s*(.-)%s*$")
    if model == "" then
        model = "gemini-3.1-flash-lite"
    end

    local url = "https://generativelanguage.googleapis.com/v1beta/models/" .. model .. ":generateContent?key=" .. api_key
    local payload = rc.json_encode({
        contents = {
            {
                parts = {
                    { text = prompt },
                },
            },
        },
        generationConfig = {
            temperature = 0.1,
            maxOutputTokens = 1500,
        },
    })

    local status, body = rc.http_post(url, payload, { ["Content-Type"] = "application/json" })
    if status == 429 or status == 503 then
        local fallback_url = "https://generativelanguage.googleapis.com/v1beta/models/gemini-3.5-flash-lite:generateContent?key=" .. api_key
        status, body = rc.http_post(fallback_url, payload, { ["Content-Type"] = "application/json" })
    end

    if status < 200 or status >= 300 then
        rc.log("GeminiTranslate HTTP " .. tostring(status) .. ", falling back to Google Translate")
        return google_fallback(text, from_lang, target_lang)
    end

    local ok, data = pcall(rc.json_decode, body)
    if not ok or type(data) ~= "table" then
        return google_fallback(text, from_lang, target_lang)
    end

    local candidates = data.candidates
    if type(candidates) ~= "table" or not candidates[1] then
        return google_fallback(text, from_lang, target_lang)
    end
    local content = candidates[1].content
    if type(content) ~= "table" or type(content.parts) ~= "table" or not content.parts[1] then
        return google_fallback(text, from_lang, target_lang)
    end

    local res = tostring(content.parts[1].text or ""):match("^%s*(.-)%s*$")
    if res == "" then
        return google_fallback(text, from_lang, target_lang)
    end

    res = clean_output(res, text)
    return restore_tokens(res, tokens)
end

local FROM_OPTS = {
    { "Detect language", "Detect language" },
    { "English", "English" },
    { "Vietnamese", "Vietnamese" },
    { "Korean", "Korean" },
    { "Japanese", "Japanese" },
    { "Chinese", "Chinese" },
}

local TO_OPTS = {
    { "Vietnamese", "Vietnamese" },
    { "English", "English" },
    { "Korean", "Korean" },
    { "Japanese", "Japanese" },
    { "Chinese", "Chinese" },
}

return definePlugin({
    id = "GeminiTranslate",
    name = "Translate",
    description = "Translate incoming and outgoing messages with Google Gemini (with Google Translate fallback).",
    authors = { "Rencord" },
    vencord_equivalent = "Translate",
    default_enabled = true,

    settings = {
        {
            key = "incomingFrom",
            type = "select",
            label = "Language incoming messages are translated from",
            description = "",
            default = "Detect language",
            options = FROM_OPTS,
        },
        {
            key = "incomingLang",
            type = "select",
            label = "Language incoming messages are translated to",
            description = "",
            default = "Vietnamese",
            options = TO_OPTS,
        },
        {
            key = "outgoingFrom",
            type = "select",
            label = "Language your messages are translated from",
            description = "",
            default = "Detect language",
            options = FROM_OPTS,
        },
        {
            key = "outgoingLang",
            type = "select",
            label = "Language your messages are translated to",
            description = "",
            default = "English",
            options = TO_OPTS,
        },
        {
            key = "autoTranslateOutgoing",
            type = "bool",
            label = "Auto Translate",
            description = "Automatically translate your messages before sending. You can also Shift+click or right-click the translate button to toggle this",
            default = false,
        },
        {
            key = "geminiApiKey",
            type = "text",
            label = "Gemini API Key",
            description = "Optional: your Google Gemini API key from aistudio.google.com (falls back to Google Translate if empty).",
            placeholder = "AIza...",
            default = "",
        },
        {
            key = "model",
            type = "text",
            label = "Gemini Model",
            description = "Model ID to use (fallback: gemini-2.5-flash-lite).",
            placeholder = "gemini-3.1-flash-lite",
            default = "gemini-3.1-flash-lite",
        },
    },

    before_send = function(msg, settings)
        if not settings.autoTranslateOutgoing then
            return true
        end
        local translated = translate_text(
            msg.content,
            settings.outgoingFrom or "Detect language",
            settings.outgoingLang or "English",
            settings,
            msg.context
        )
        if translated and translated ~= "" then
            msg.content = translated
        end
        return true
    end,

    message_actions = function(msg, _settings)
        if not msg.content or msg.content == "" then
            return {}
        end
        return {
            { id = "gemini-translate", label = "Translate", danger = false },
        }
    end,

    message_toolbar_actions = function(msg, _settings)
        if not msg.content or msg.content == "" then
            return {}
        end
        return {
            { id = "gemini-translate", label = "Translate", danger = false },
        }
    end,

    composer_button = function(settings)
        local on = settings.autoTranslateOutgoing == true
        return {
            id = "toggle-auto-translate",
            tooltip = "Open Translate Modal",
            active = on,
        }
    end,

    run_composer_action = function(action_id, settings)
        if action_id == "toggle-auto-translate" then
            return {
                set_key = "autoTranslateOutgoing",
                value = not (settings.autoTranslateOutgoing == true),
            }
        end
        return nil
    end,

    run_message_action = function(action_id, msg, settings)
        if action_id ~= "gemini-translate" then
            return nil
        end
        local from_lang = settings.incomingFrom or "Detect language"
        local translated = translate_text(
            msg.content,
            from_lang,
            settings.incomingLang or "Vietnamese",
            settings,
            nil
        )
        if translated and translated ~= "" then
            return {
                translated = translated,
                source = from_lang,
            }
        end
        return nil
    end,
})
