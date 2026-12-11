use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use serde_json::json;

impl Engine {
    pub async fn text_turn(self: Arc<Self>, text: String, speak: bool) {
        let _ = self.text_turn_reply(text, speak, None).await;
    }

    pub async fn text_turn_reply(
        self: Arc<Self>,
        text: String,
        speak: bool,
        skip_plugin: Option<String>,
    ) -> Result<String, String> {
        let started = std::time::Instant::now();
        let source = skip_plugin.as_deref().unwrap_or("панель").to_string();
        let text = text.trim();
        if text.is_empty() {
            return Err("Пустой запрос".into());
        }
        let phrase = self.listener.phrase();
        let command = if phrase == crate::wake_profiles::DEFAULT_PHRASE {
            text.to_owned()
        } else {
            fastcmd::command_for_phrase(text, &phrase)
        };
        let command = command.as_str();
        if fastcmd::is_stop(command) {
            let e = self.clone();
            let all = fastcmd::is_stop_all(command);
            let _ = tokio::task::spawn_blocking(move || {
                if all {
                    e.stop("написали стоп")
                } else {
                    e.end_chat("написали стоп")
                }
            })
            .await;
            self.journal.note("стоп", text, "");
            return Ok("Остановил.".into());
        }
        let s = self.store.get();
        let p = s.active_profile();
        let llm_engine = p.effective_llm_engine();
        let llm_model = p.effective_llm_model();
        let model = if !llm_model.is_empty() {
            llm_model
        } else if !llm_engine.is_empty() {
            llm_engine
        } else if !p.backend_model.is_empty() {
            &p.backend_model
        } else {
            &p.engine
        };
        let id = self.journal.new_turn("текст", model);
        self.journal.update(id, |t| {
            t.text = text.into();
            t.live = true;
        });
        let epoch = self.speech_epoch.load(Ordering::SeqCst);
        let iot_sound = Arc::new(std::sync::Mutex::new(None::<String>));
        let work = async {
            if let Some(question) = fastcmd::clarification(command) {
                return Ok(question.into());
            }
            if s.profiles.len() > 1
                && let Some(target) = fastcmd::profile_switch_target(command)
            {
                return Ok(match self.tools.switch_profile(&target) {
                    Ok(answer) | Err(answer) => answer,
                });
            }
            match self.host.command_outcome(command, skip_plugin.as_deref()).await {
                crate::plugins::CommandOutcome::Handled(answer) => return Ok(answer),
                crate::plugins::CommandOutcome::Passthrough => {
                    if p.is_classic() && p.effective_llm_engine() == "local" {
                        return Ok("Локальный режим: команда не распознана.".into());
                    }
                    let (context, defs) = self.tools.prepare_except(skip_plugin.as_deref()).await;
                    let instructions = format!(
                        "{}{}{}\n{context}",
                        self.instructions(&s, &p),
                        rules::TEXT_RULES,
                        rules::BACKEND_RULES
                    );
                    return crate::llm::ask_with_pool(
                        &self.host,
                        &s,
                        &p,
                        &instructions,
                        text,
                        &self.tools,
                        defs,
                        Some(&self.gemini_pool),
                    )
                    .await;
                }
                crate::plugins::CommandOutcome::None => {}
            }
            if let Some(answer) = self.music.control(&self.host, command).await {
                return Ok(answer);
            }
            if let Some(answer) = self.music.play_intent(&self.host, command).await {
                return Ok(answer);
            }
            if let Some(on) = crate::bluetooth::parse_bt_command(command) {
                return Ok(if on {
                    crate::bluetooth::enable_pairing(None).unwrap_or_else(|e| format!("Bluetooth: {e}"))
                } else {
                    crate::bluetooth::disable().unwrap_or_else(|e| format!("Bluetooth: {e}"))
                });
            }
            if (s.native_timers || s.standalone_no_alice)
                && let Some(answer) = self.tools.timers.as_ref().and_then(|tm| {
                    let now = s.now();
                    tm.handle_voice(command, &now)
                })
            {
                return Ok(answer);
            }
            if (!s.use_home("alice") || s.standalone_no_alice || !crate::speakervol::is_alice_available())
                && let Some(va) = crate::speakervol::parse_volume_command(command)
            {
                return Ok(match va {
                    crate::speakervol::VolumeAction::Mute(m) => {
                        let _ = crate::speakervol::set_mute(m);
                        self.leds.set_muted(m);
                        if m { "Микрофон выключен.".into() } else { "Микрофон включён.".into() }
                    }
                    crate::speakervol::VolumeAction::Set(lvl) => {
                        let _ = crate::speakervol::set_alice_volume(lvl);
                        self.leds.flash_volume(lvl);
                        format!("Громкость {lvl}.")
                    }
                    crate::speakervol::VolumeAction::Step(d) => {
                        let next = (crate::speakervol::speaker_volume().unwrap_or(5) + d).clamp(0, 10);
                        let _ = crate::speakervol::set_alice_volume(next);
                        self.leds.flash_volume(next);
                        format!("Громкость {next}.")
                    }
                });
            }
            if let Some(answer) = self.tools.ha_vacuum(command).await {
                return Ok(answer);
            }
            if let Some(r) = self.tools.fast_smart_home(command).await {
                if r.ok && r.silent {
                    *iot_sound.lock().unwrap() = Some(command.to_string());
                }
                return Ok(r.answer);
            }
            if !s.standalone_no_alice
                && let Some(command) = fastcmd::alice_skill_for(command, s.use_home("yandexmusic"))
            {
                let answer = format!("Передал Алисе: {command}");
                tokio::task::spawn_blocking(move || alice::text(&command, false))
                    .await
                    .map_err(|e| e.to_string())??;
                return Ok(answer);
            }
            if p.is_classic() && p.effective_llm_engine() == "local" {
                return Ok("Локальный режим: команда не распознана.".into());
            }
            let (context, defs) = self.tools.prepare_except(skip_plugin.as_deref()).await;
            let instructions = format!(
                "{}{}{}\n{context}",
                self.instructions(&s, &p),
                rules::TEXT_RULES,
                rules::BACKEND_RULES
            );
            crate::llm::ask_with_pool(
                &self.host,
                &s,
                &p,
                &instructions,
                text,
                &self.tools,
                defs,
                Some(&self.gemini_pool),
            )
            .await
        };
        let result = tokio::select! {
            value = tokio::time::timeout(Duration::from_secs(90), work) => {
                value.unwrap_or_else(|_| Err("Запрос не завершился за 90 с".into()))
            }
            _ = async {
                loop {
                    let wait = self.speech_notify.notified();
                    if self.speech_epoch.load(Ordering::SeqCst) != epoch { break; }
                    wait.await;
                }
            } => Err("Запрос отменён".into()),
        };
        self.journal.update(id, |t| {
            t.live = false;
            match &result {
                Ok(answer) => t.answer = answer.clone(),
                Err(error) => t.error = error.clone(),
            }
        });
        self.journal.remember(id);
        match &result {
            Ok(answer) => log::info!(
                "текст ({source}): ответ за {:.2} с ({} симв.)",
                started.elapsed().as_secs_f64(),
                answer.chars().count()
            ),
            Err(error) => log::warn!(
                "текст ({source}): ошибка за {:.2} с: {error}",
                started.elapsed().as_secs_f64()
            ),
        }
        if speak
            && self.speech_epoch.load(Ordering::SeqCst) == epoch
            && let Ok(answer) = &result
        {
            let e = self.clone();
            let cmd = iot_sound.lock().unwrap().take();
            let text = answer.clone();
            let _ = tokio::task::spawn_blocking(move || match cmd {
                Some(cmd) => e.iot_earcon(&cmd, true),
                None => {
                    if let Err(err) = e.say_aloud(&text, Duration::from_secs(45)) {
                        log::info!("озвучка: {err}");
                    }
                }
            })
            .await;
        }
        result
    }

    pub async fn transcribe_audio(
        &self,
        audio_b64: &str,
        format: &str,
        language: Option<&str>,
    ) -> Result<String, String> {
        let started = std::time::Instant::now();
        let fmt = format.trim().to_ascii_lowercase();
        let fmt = if fmt.is_empty() { "ogg" } else { fmt.as_str() };
        let mime = match fmt {
            "ogg" => "audio/ogg",
            "wav" => "audio/wav",
            "mp3" => "audio/mpeg",
            "m4a" => "audio/mp4",
            "webm" => "audio/webm",
            _ => return Err("Неподдерживаемый формат аудио (нужны ogg, wav, mp3, m4a или webm)".into()),
        };
        let clean_b64 = audio_b64.trim();
        let raw = B64
            .decode(clean_b64)
            .map_err(|_| "Некорректные данные аудио base64".to_string())?;
        if raw.is_empty() || raw.len() > 4 * 1024 * 1024 {
            return Err("Размер голосового сообщения: от 1 байта до 4 МБ".into());
        }

        let s = self.store.get();
        let p = s.active_profile();
        let lang = language
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .or_else(|| (!s.language.trim().is_empty()).then_some(s.language.trim()));

        #[derive(Clone, PartialEq, Eq)]
        enum SttProvider {
            ChatGpt,
            OpenAi,
            ElevenLabs,
            Gemini,
            CustomPlugin(String),
        }

        let classic_stt = p.effective_stt_engine();
        let has_chatgpt = matches!(fmt, "ogg" | "wav")
            && crate::chatgpt::signed_in(&s.chatgpt)
            && self.host.provider("chatgpt").is_ok();
        let has_openai = !s.openai_key.trim().is_empty() && self.host.provider("openai").is_ok();
        let has_eleven = !s.elevenlabs_key.trim().is_empty() && self.host.provider("elevenlabs").is_ok();
        let gemini_keys = crate::gemini_pool::effective_keys(&s.gemini_keys, &s.gemini_key);
        let has_gemini = !gemini_keys.is_empty() && self.host.provider("gemini").is_ok();
        let custom_stt = (!matches!(classic_stt, "" | "openai" | "elevenlabs")
            && fmt == "wav"
            && self.host.supports_stt(classic_stt))
        .then(|| SttProvider::CustomPlugin(classic_stt.to_string()));

        let mut candidates = Vec::new();
        let mut push_unique = |cand: SttProvider| {
            if !candidates.contains(&cand) {
                candidates.push(cand);
            }
        };

        if p.is_classic() {
            match classic_stt {
                "openai" if has_openai => push_unique(SttProvider::OpenAi),
                "elevenlabs" if has_eleven => push_unique(SttProvider::ElevenLabs),
                _ => {
                    if let Some(custom) = &custom_stt {
                        push_unique(custom.clone());
                    }
                }
            }
        } else {
            match p.engine.as_str() {
                "chatgpt" if has_chatgpt => push_unique(SttProvider::ChatGpt),
                "openai" | "live" | "" if has_openai => push_unique(SttProvider::OpenAi),
                "eleven_realtime" | "elevenlabs" if has_eleven => push_unique(SttProvider::ElevenLabs),
                "gemini" if has_gemini => push_unique(SttProvider::Gemini),
                _ => {}
            }
        }

        if has_chatgpt {
            push_unique(SttProvider::ChatGpt);
        }
        if has_openai {
            push_unique(SttProvider::OpenAi);
        }
        if has_eleven {
            push_unique(SttProvider::ElevenLabs);
        }
        if has_gemini {
            push_unique(SttProvider::Gemini);
        }
        if let Some(custom) = custom_stt {
            push_unique(custom);
        }

        if candidates.is_empty() {
            return Err("Для расшифровки голосовых подключите ChatGPT по подписке, OpenAI, ElevenLabs или Gemini в «Подключениях».".into());
        }

        let mut primary_err: Option<String> = None;
        for (idx, cand) in candidates.iter().enumerate() {
            let is_primary = idx == 0;
            let (name, res): (&str, Result<String, String>) = match cand {
                SttProvider::ChatGpt => {
                    let model_res = match self.host.provider("chatgpt") {
                        Ok(provider) => {
                            let res = provider
                                .request(
                                    "voice.transcribe",
                                    json!({
                                        "audio": clean_b64,
                                        "format": fmt,
                                        "language": lang.unwrap_or(""),
                                        "voice": p.voice
                                    }),
                                    Duration::from_secs(85),
                                )
                                .await;
                            let warm = provider.clone();
                            tokio::spawn(async move {
                                let _ = warm.request("voice.warm", json!({}), Duration::from_secs(5)).await;
                            });
                            res.and_then(|v| {
                                let t = v.as_str().or_else(|| v["text"].as_str()).unwrap_or("").trim();
                                if t.is_empty() {
                                    Err("Речь не распознана".into())
                                } else {
                                    Ok(t.to_string())
                                }
                            })
                        }
                        Err(err) => Err(err),
                    };
                    ("chatgpt", model_res)
                }
                SttProvider::OpenAi => {
                    let m = if is_primary && p.is_classic() { p.stt_model.as_str() } else { "" };
                    ("openai", stt_cloud(&self.host, "openai", &s.openai_key, clean_b64, fmt, m, lang).await)
                }
                SttProvider::ElevenLabs => {
                    let m = if is_primary && p.is_classic() { p.stt_model.as_str() } else { "" };
                    ("elevenlabs", stt_cloud(&self.host, "elevenlabs", &s.elevenlabs_key, clean_b64, fmt, m, lang).await)
                }
                SttProvider::Gemini => (
                    "gemini",
                    stt_gemini(&self.host, &self.gemini_pool, &s, &gemini_keys, clean_b64, mime, lang).await,
                ),
                SttProvider::CustomPlugin(id) => {
                    let r = self
                        .host
                        .plugin_stt(
                            id,
                            json!({
                                "audio_b64": clean_b64,
                                "format": "wav",
                                "rate": 16000,
                                "model": p.stt_model,
                                "language": lang.unwrap_or("")
                            }),
                        )
                        .await
                        .and_then(|v| {
                            let text = v.as_str().or_else(|| v["text"].as_str()).unwrap_or("").trim();
                            if text.is_empty() {
                                Err("Речь не распознана".into())
                            } else {
                                Ok(text.to_string())
                            }
                        });
                    (id.as_str(), r)
                }
            };

            match res {
                Ok(text) => {
                    log::info!("STT ({name}): распознано за {:.2} с", started.elapsed().as_secs_f64());
                    return Ok(text);
                }
                Err(err) => {
                    log::warn!("STT ({name}): ошибка: {err}");
                    if primary_err.is_none() {
                        primary_err = Some(err);
                    }
                }
            }
        }

        Err(primary_err.unwrap_or_else(|| {
            "Для расшифровки голосовых подключите ChatGPT по подписке, OpenAI, ElevenLabs или Gemini в «Подключениях».".into()
        }))
    }
}

async fn stt_cloud(
    host: &crate::plugins::Host,
    id: &str,
    key: &str,
    audio_b64: &str,
    format: &str,
    configured_model: &str,
    language: Option<&str>,
) -> Result<String, String> {
    let model = crate::settings::batch_stt_model(id, configured_model);
    let response = host
        .provider(id)?
        .request(
            id,
            json!({
                "op": "stt",
                "key": key,
                "model": model,
                "format": format,
                "language": language.unwrap_or(""),
                "audio": audio_b64
            }),
            Duration::from_secs(45),
        )
        .await?;
    let text = response
        .as_str()
        .or_else(|| response["text"].as_str())
        .unwrap_or("")
        .trim();
    if text.is_empty() {
        Err("Речь не распознана".into())
    } else {
        Ok(text.to_string())
    }
}

async fn stt_gemini(
    host: &crate::plugins::Host,
    pool: &crate::gemini_pool::GeminiPool,
    s: &Settings,
    all_keys: &[String],
    audio_b64: &str,
    mime: &str,
    language: Option<&str>,
) -> Result<String, String> {
    let models = [
        "gemini-2.5-flash".to_string(),
        crate::llm::GEMINI_TEXT_MODEL.to_string(),
        "gemini-2.5-flash-lite".to_string(),
    ];
    let prompt = match language {
        Some(lang) => format!(
            "Дословно расшифруй речь из этого аудио (подсказка языка: {lang}, но сохраняй язык оригинала). Верни ТОЛЬКО расшифрованный текст без кавычек и пояснений."
        ),
        None => "Дословно расшифруй речь из этого аудио. Верни ТОЛЬКО расшифрованный текст без кавычек и пояснений.".into(),
    };
    let body = json!({
        "contents": [{
            "role": "user",
            "parts": [
                { "text": prompt },
                { "inlineData": { "mimeType": mime, "data": audio_b64 } }
            ]
        }]
    });
    let tz = jiff::tz::TimeZone::get(&s.timezone).unwrap_or(jiff::tz::TimeZone::UTC);
    let cands = pool.candidates(all_keys, &s.gemini_key, &models, crate::gemini_pool::now_unix());
    if cands.is_empty() {
        let f = pool.all_exhausted_failure(all_keys, &models, crate::gemini_pool::now_unix(), &tz);
        return Err(f.detail);
    }
    let provider = host.provider("gemini")?;
    let mut overloaded_models = std::collections::HashSet::new();
    let mut last_err: Option<String> = None;
    for (i, cand) in cands.iter().enumerate() {
        if overloaded_models.contains(&cand.model) {
            continue;
        }
        match provider
            .request(
                "gemini",
                json!({"op": "text", "key": &cand.key, "model": &cand.model, "body": body}),
                Duration::from_secs(25),
            )
            .await
        {
            Ok(val) => {
                pool.record_success(&cand.key, &cand.model);
                let mut answer = String::new();
                if let Some(parts) = val["candidates"][0]["content"]["parts"].as_array() {
                    for part in parts {
                        if let Some(text) = part["text"].as_str().filter(|_| part["thought"] != true) {
                            answer.push_str(text);
                        }
                    }
                }
                let clean = answer.trim();
                return if clean.is_empty() {
                    Err("Речь не распознана".into())
                } else {
                    Ok(clean.to_string())
                };
            }
            Err(err) => {
                last_err = Some(err.clone());
                let overloaded = err.contains("503")
                    || err.contains("UNAVAILABLE")
                    || err.contains("overloaded")
                    || err.contains("не ответил вовремя");
                if overloaded {
                    overloaded_models.insert(cand.model.clone());
                    continue;
                }
                let failure = crate::voice_error::classify(
                    "gemini",
                    crate::voice_error::Stage::Connect,
                    &err,
                    None,
                    false,
                );
                if pool
                    .record_failure(
                        &cand.key,
                        cand.key_index,
                        &cand.model,
                        &failure,
                        crate::gemini_pool::now_unix(),
                        &tz,
                    )
                    .is_some()
                {
                    if i + 1 < cands.len() {
                        continue;
                    }
                    let final_f = pool.all_exhausted_failure(
                        all_keys,
                        &models,
                        crate::gemini_pool::now_unix(),
                        &tz,
                    );
                    return Err(final_f.detail);
                }
                return Err(err);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| "Все ключи Gemini в лимите".into()))
}
