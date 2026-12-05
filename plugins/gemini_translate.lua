-- Gemini Translate plugin for Rencord (ported from Vencord Gemini Translate)
-- Add via: Settings -> Rencord Plugins -> + Add Plugin

local function protect_tokens(text)
    local tokens = {}
    local function stash(m)
        tokens[#tokens + 1] = m
        return "__EMO_" .. (#tokens - 1) .. "__"
    end
    local out = text:gsub("<a?:[%w_]+:%d+>", stash)
    out = out:gsub("<@[!&]?%d+>", stash)
    out = out:gsub("<#%d+>", stash)
    return out, tokens
end

local function restore_tokens(text, tokens)
    return (text:gsub("__EMO_(%d+)__", function(idx)
        return tokens[tonumber(idx) + 1] or ""
    end))
end

local function translate_text(text, target_lang, settings)
    local api_key = (settings.geminiApiKey or ""):match("^%s*(.-)%s*$")
    if api_key == "" then
        rc.log("GeminiTranslate: missing Gemini API Key")
        return nil
    end

    local stripped = text:gsub("<a?:[%w_]+:%d+>", ""):gsub("<@[!&]?%d+>", ""):gsub("<#%d+>", ""):match("^%s*(.-)%s*$")
    if stripped == "" then
        return text
    end

    local protected, tokens = protect_tokens(text)
    local prompt = table.concat({
        "You are an expert native chat translator. Your ONLY job is to translate the input message into " .. target_lang .. ".",
        "",
        "STRICT REQUIREMENTS:",
        "1. The output MUST be 100% in " .. target_lang .. ". NEVER output in the source language.",
        "2. Sound authentic and natural for real online chat in " .. target_lang .. ".",
        "3. Express the exact human intent, tone, and humor rather than word-for-word translation.",
        "4. PUNCTUATION RULE: Do NOT add question marks (?), exclamation marks (!), or trailing periods (.) unless the original input explicitly has them.",
        "5. Keep any placeholder tokens like __EMO_0__ exactly in place.",
        "6. Output ONLY the raw translated text in " .. target_lang .. ", no notes or quotes.",
        "",
        ">>> TEXT TO TRANSLATE:",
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
        local fallback_url = "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash-lite:generateContent?key=" .. api_key
        status, body = rc.http_post(fallback_url, payload, { ["Content-Type"] = "application/json" })
    end

    if status < 200 or status >= 300 then
        rc.log("GeminiTranslate HTTP " .. tostring(status) .. ": " .. tostring(body))
        return nil
    end

    local ok, data = pcall(rc.json_decode, body)
    if not ok or type(data) ~= "table" then
        return nil
    end

    local candidates = data.candidates
    if type(candidates) ~= "table" or not candidates[1] then
        return nil
    end
    local content = candidates[1].content
    if type(content) ~= "table" or type(content.parts) ~= "table" or not content.parts[1] then
        return nil
    end

    local res = tostring(content.parts[1].text or ""):match("^%s*(.-)%s*$")
    if res == "" then
        return nil
    end

    if not text:find("[%?]") then
        res = res:gsub("[%?]+$", ""):match("^%s*(.-)%s*$")
    end
    if not text:find("[!]") then
        res = res:gsub("[!]+$", ""):match("^%s*(.-)%s*$")
    end
    if not text:find("[%.]") then
        res = res:gsub("[%.]+$", ""):match("^%s*(.-)%s*$")
    end

    return restore_tokens(res, tokens)
end

return definePlugin({
    id = "GeminiTranslate",
    name = "Gemini Translate",
    description = "Translate outgoing messages and right-click messages using Google Gemini.",
    authors = { "Rencord" },
    vencord_equivalent = "Translate",
    default_enabled = true,

    settings = {
        {
            key = "geminiApiKey",
            type = "text",
            label = "Gemini API Key",
            description = "Your Google Gemini API key from aistudio.google.com.",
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
        {
            key = "autoTranslateOutgoing",
            type = "bool",
            label = "Auto-translate outgoing messages",
            description = "Automatically translate your messages before sending.",
            default = false,
        },
        {
            key = "outgoingLang",
            type = "select",
            label = "Outgoing target language",
            description = "Language to translate your outgoing messages into.",
            default = "English",
            options = {
                { "English", "English" },
                { "Vietnamese", "Vietnamese" },
                { "Korean", "Korean" },
                { "Japanese", "Japanese" },
                { "Chinese", "Chinese" },
            },
        },
        {
            key = "incomingLang",
            type = "select",
            label = "Context menu target language",
            description = "Language used when right-clicking a message -> Translate with Gemini.",
            default = "Vietnamese",
            options = {
                { "Vietnamese", "Vietnamese" },
                { "English", "English" },
                { "Korean", "Korean" },
                { "Japanese", "Japanese" },
                { "Chinese", "Chinese" },
            },
        },
    },

    before_send = function(msg, settings)
        if not settings.autoTranslateOutgoing then
            return true
        end
        local translated = translate_text(msg.content, settings.outgoingLang or "English", settings)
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
            { id = "gemini-translate", label = "Translate with Gemini", danger = false },
        }
    end,

    message_toolbar_actions = function(msg, _settings)
        if not msg.content or msg.content == "" then
            return {}
        end
        return {
            { id = "gemini-translate", label = "Translate with Gemini", danger = false },
        }
    end,

    composer_button = function(settings)
        local on = settings.autoTranslateOutgoing == true
        return {
            id = "toggle-auto-translate",
            tooltip = on and "Auto-translate outgoing: ON" or "Auto-translate outgoing: OFF",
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
        local translated = translate_text(msg.content, settings.incomingLang or "Vietnamese", settings)
        if translated and translated ~= "" then
            msg.content = translated
        end
        return nil
    end,
})
