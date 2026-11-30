use super::*;
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Draft {
    pub title: String,
    pub description: String,
    pub privacy: String,
    pub schedule: String,
    pub category: String,
    pub made_for_kids: bool,
    pub audience_set: bool,
    pub auto_start: bool,
    pub thumbnail: String,
    /// A stream key (its YouTube id) chosen by hand; empty picks one automatically.
    pub stream: String,
}
impl Default for Draft {
    fn default() -> Self {
        Self {
            title: String::new(),
            description: String::new(),
            privacy: "public".into(),
            schedule: String::new(),
            category: "20".into(),
            made_for_kids: false,
            audience_set: false,
            auto_start: true,
            thumbnail: String::new(),
            stream: String::new(),
        }
    }
}
impl Draft {
    pub fn body(&self) -> Result<Value> {
        ensure!(
            !self.title.trim().is_empty() && self.title.chars().count() <= 100,
            "Title must contain 1–100 characters"
        );
        ensure!(
            self.description.chars().count() <= 5000,
            "Description exceeds 5,000 characters"
        );
        ensure!(
            ["public", "unlisted", "private"].contains(&self.privacy.as_str()),
            "Choose visibility"
        );
        ensure!(
            self.audience_set,
            "Choose whether this broadcast is made for kids"
        );
        let time = scheduled_time(&self.schedule)?;
        Ok(
            j!({"snippet":{"title":self.title.trim(),"description":self.description,"scheduledStartTime":time},"status":{"privacyStatus":self.privacy,"selfDeclaredMadeForKids":self.made_for_kids},"contentDetails":{"enableAutoStart":self.auto_start,"enableAutoStop":false,"enableDvr":true,"monitorStream":{"enableMonitorStream":false}}}),
        )
    }
}
// Local wall-clock input is deliberately round-tripped: reject normalized invalid dates/DST gaps.
/// The title of the one stream key Rosorah makes, when a channel has no key to use.
const REUSABLE_STREAM: &str = "Rosorah";
/// The stream with this key (its stream name), if it's one of the channel's.
pub(super) fn stream_with_key(streams: &[Value], key: &str) -> Option<String> {
    let key = key.trim();
    streams.iter().find(|s| !key.is_empty() && s["cdn"]["ingestionInfo"]["streamName"].as_str() == Some(key)).and_then(|s| s["id"].as_str()).map(Into::into)
}
/// The stream a new landscape broadcast goes out on: the key in Streaming settings, else YouTube's
/// default key, else Rosorah's own reusable one. None means there's none yet (one is made).
fn landscape_stream(streams: &[Value], key: &str) -> Option<String> {
    stream_with_key(streams, key)
        .or_else(|| streams.iter().find(|s| s["snippet"]["isDefaultStream"].as_bool() == Some(true)).and_then(|s| s["id"].as_str()).map(Into::into))
        .or_else(|| streams.iter().find(|s| s["snippet"]["title"].as_str() == Some(REUSABLE_STREAM)).and_then(|s| s["id"].as_str()).map(Into::into))
}
fn scheduled_time(input: &str) -> Result<String> {
    let local = if input.trim().is_empty() {
        gst::glib::DateTime::from_unix_local((now()/1000+120) as i64)?
    } else {
        let bytes=input.as_bytes();
        ensure!(bytes.len()==16 && bytes[4]==b'-' && bytes[7]==b'-' && bytes[10]==b' ' && bytes[13]==b':' && bytes.iter().enumerate().all(|(i,b)|[4,7,10,13].contains(&i)||b.is_ascii_digit()), "Schedule format: YYYY-MM-DD HH:MM (your computer's local time)");
        let number=|a:usize,b:usize| input[a..b].parse::<i32>();
        let local=gst::glib::DateTime::new(&gst::glib::TimeZone::local(),number(0,4)?,number(5,7)?,number(8,10)?,number(11,13)?,number(14,16)?,0.)?;
        ensure!(local.format("%Y-%m-%d %H:%M")?.as_str()==input,"Invalid date or local daylight-saving time");
        ensure!(local.to_unix()>(now()/1000) as i64,"Schedule must be in the future");
        local
    };
    Ok(local.to_utc()?.format("%Y-%m-%dT%H:%M:%SZ")?.to_string())
}

/// A thumbnail as YouTube takes it: a JPEG or PNG up to 2 MiB. Anything else (WebP, GIF, or a
/// picture too big) is turned into a JPEG that fits.
pub(crate) fn thumbnail_bytes(path: &str) -> Result<(Vec<u8>, &'static str)> {
    use std::io::Read;
    const MAX: usize = 2 * 1024 * 1024;
    let mut bytes = vec![];
    std::fs::File::open(path)?
        .take(32 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 32 * 1024 * 1024, "That picture is too big for a thumbnail");
    let format = image::guess_format(&bytes).map_err(|_| anyhow::anyhow!("Choose a picture (JPEG, PNG, WebP or GIF)"))?;
    let mut reader = image::ImageReader::new(std::io::Cursor::new(&bytes)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(256 * 1024 * 1024);
    reader.limits(limits);
    let picture = reader.decode()?;
    match format {
        image::ImageFormat::Png if bytes.len() <= MAX => return Ok((bytes, "image/png")),
        image::ImageFormat::Jpeg if bytes.len() <= MAX => return Ok((bytes, "image/jpeg")),
        _ => {}
    }
    // YouTube shows thumbnails at 1280×720, so that's plenty.
    let picture = if picture.width() > 1920 || picture.height() > 1080 { picture.resize(1920, 1080, image::imageops::FilterType::Lanczos3) } else { picture };
    let rgb = picture.to_rgb8();
    for quality in [92, 80, 65] {
        let mut out = vec![];
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality).encode_image(&rgb)?;
        if out.len() <= MAX {
            return Ok((out, "image/jpeg"));
        }
    }
    anyhow::bail!("Couldn't make that picture small enough for a YouTube thumbnail (2 MiB)")
}
impl Session {
    pub(super) fn bind_broadcast(
        &self,
        id: &str,
        stream: &str,
        client: &Client,
        token: &Token,
    ) -> Result<()> {
        json(
            self.yt(client, token, reqwest::Method::POST, "liveBroadcasts/bind")
                .query(&[
                    ("id", id),
                    ("streamId", stream),
                    ("part", "id,contentDetails"),
                ]),
        )?;
        Ok(())
    }
    pub(super) fn upload_thumbnail(
        &self,
        id: &str,
        path: &str,
        client: &Client,
        token: &Token,
    ) -> Result<()> {
        let (bytes, mime) = thumbnail_bytes(path)?;
        json(
            client
                .post("https://www.googleapis.com/upload/youtube/v3/thumbnails/set")
                .bearer_auth(&token.access)
                .query(&[("videoId", id), ("uploadType", "media")])
                .header("Content-Type", mime)
                .body(bytes),
        )?;
        Ok(())
    }
    /// Links a new broadcast to its stream key, then sets its category and thumbnail.
    fn finish_broadcast(&self, id: &str, stream: &str, draft: &Draft, client: &Client, token: &Token) -> Result<()> {
        self.bind_broadcast(id, stream, client, token)?;
        if !draft.category.is_empty() {
            let v = json(
                self.yt(client, token, reqwest::Method::GET, "videos")
                    .query(&[("part", "snippet"), ("id", id)]),
            )?;
            let body = updated_video(&v["items"][0], &draft.title, &draft.category, None)?;
            json(
                self.yt(client, token, reqwest::Method::PUT, "videos")
                    .query(&[("part", "snippet")])
                    .json(&body),
            )?;
        }
        if !draft.thumbnail.is_empty() {
            self.upload_thumbnail(id, &draft.thumbnail, client, token)?;
        }
        Ok(())
    }
    /// The upcoming or live broadcast on the portrait stream key that goes with the selected one:
    /// the one with the same title, else any. Empty when there's no portrait key or broadcast.
    pub(super) fn portrait_pair(&self, title: &str, client: &Client, token: &Token) -> Result<String> {
        if self.portrait_stream.is_empty() {
            return Ok(String::new());
        }
        let stream = &self.portrait_stream;
        let v = json(
            self.yt(client, token, reqwest::Method::GET, "liveBroadcasts")
                .query(&[("part", "snippet,status,contentDetails"), ("mine", "true"), ("broadcastType", "all"), ("maxResults", "50")]),
        )?;
        let on_stream: Vec<&Value> = v["items"].as_array().into_iter().flatten()
            .filter(|b| b["contentDetails"]["boundStreamId"].as_str() == Some(stream.as_str()))
            .filter(|b| b["id"].as_str().is_some_and(|id| id != self.broadcast))
            .filter(|b| !matches!(b["status"]["lifeCycleStatus"].as_str(), Some("complete" | "revoked")))
            .collect();
        let pick = on_stream.iter().find(|b| b["snippet"]["title"].as_str() == Some(title)).or(on_stream.first());
        Ok(pick.and_then(|b| b["id"].as_str()).unwrap_or_default().into())
    }
    /// This channel's stream keys.
    pub(super) fn streams(&self, client: &Client, token: &Token) -> Result<Vec<Value>> {
        let v = json(
            self.yt(client, token, reqwest::Method::GET, "liveStreams")
                .query(&[("part", "id,snippet,cdn"), ("mine", "true"), ("maxResults", "50")]),
        )?;
        Ok(v["items"].as_array().cloned().unwrap_or_default())
    }
    /// Rosorah's own reusable stream key, made the first time it's needed and used from then on.
    fn reusable_stream(&self, client: &Client, token: &Token) -> Result<String> {
        let value = json(self.yt(client, token, reqwest::Method::POST, "liveStreams")
            .query(&[("part", "snippet,cdn,contentDetails")])
            .json(&j!({"snippet":{"title":REUSABLE_STREAM},"cdn":{"ingestionType":"rtmp","resolution":"variable","frameRate":"variable"},"contentDetails":{"isReusable":true}})))?;
        Ok(field(&value, "id")?.to_string())
    }
    pub(super) fn create_broadcast(
        &mut self,
        draft: &Draft,
        client: &Client,
        token: &Token,
        tx: &mpsc::SyncSender<Event>,
    ) -> Result<()> {
        ensure!(self.platform == Platform::YouTube, "YouTube only");
        let body = draft.body()?;
        if !draft.thumbnail.is_empty() {
            thumbnail_bytes(&draft.thumbnail)?;
        }
        let v = json(
            self.yt(client, token, reqwest::Method::POST, "liveBroadcasts")
                .query(&[("part", "snippet,status,contentDetails")])
                .json(&body),
        )?;
        let id = field(&v, "id")?.to_string();
        self.broadcast = id.clone();
        self.pair.clear();
        let _ = tx.try_send(Event::Selected(id.clone()));
        let _ = tx.try_send(Event::Metadata(draft.title.clone(), draft.category.clone(), draft.description.clone()));
        // Keep the created ID even if a follow-up action fails; never automatically create a duplicate.
        let mut portrait_note = String::new();
        let result = (|| -> Result<()> {
            let streams = self.streams(client, token)?;
            let stream = if draft.stream.is_empty() {
                match landscape_stream(&streams, &self.keys.0) {
                    Some(stream) => stream,
                    None => self.reusable_stream(client, token)?,
                }
            } else {
                draft.stream.clone()
            };
            self.finish_broadcast(&id, &stream, draft, client, token)?;
            // The portrait connection gets a broadcast of its own with the same details.
            if !self.keys.1.is_empty() {
                match stream_with_key(&streams, &self.keys.1) {
                    Some(stream) => {
                        self.portrait_stream = stream.clone();
                        let v = json(
                            self.yt(client, token, reqwest::Method::POST, "liveBroadcasts")
                                .query(&[("part", "snippet,status,contentDetails")])
                                .json(&body),
                        )?;
                        self.pair = field(&v, "id")?.to_string();
                        self.finish_broadcast(&self.pair.clone(), &stream, draft, client, token)?;
                    }
                    None => portrait_note = " The portrait stream key isn't one of this channel's keys, so it has no broadcast.".into(),
                }
            }
            Ok(())
        })();
        if let Err(e) = self.select(id.clone(), client, token, tx) {
            let _ = tx.try_send(Event::Status(format!(
                "Broadcast created; details will reconnect automatically: {e}"
            )));
        }
        self.next_discovery = Instant::now() + Duration::from_secs(120);
        let detail = match result {
            Ok(()) => format!("Broadcast made; it goes live as your stream reaches YouTube.{portrait_note}"),
            Err(e) => anyhow::bail!(
                "Created broadcast {id}, but a follow-up failed: {e}. Use the existing broadcast; do not create it again."
            ),
        };
        let _ = tx.try_send(Event::Status(detail));
        Ok(())
    }
    /// A scheduled broadcast's details, to fill in the form. Its thumbnail stays as it is on
    /// YouTube unless another is chosen.
    pub(super) fn load_scheduled(&self, id: &str, client: &Client, token: &Token) -> Result<Draft> {
        let v = json(self.yt(client, token, reqwest::Method::GET, "liveBroadcasts").query(&[("part", "snippet,status,contentDetails"), ("id", id)]))?;
        let b = &v["items"][0];
        ensure!(b.is_object(), "That scheduled broadcast isn't on YouTube anymore");
        let video = json(self.yt(client, token, reqwest::Method::GET, "videos").query(&[("part", "snippet"), ("id", id)]))?;
        let snippet = &video["items"][0]["snippet"];
        let text = |v: &Value| v.as_str().unwrap_or("").to_owned();
        Ok(Draft {
            title: text(&b["snippet"]["title"]),
            description: text(&b["snippet"]["description"]),
            category: snippet["categoryId"].as_str().unwrap_or("20").into(),
            privacy: b["status"]["privacyStatus"].as_str().unwrap_or("public").into(),
            made_for_kids: b["status"]["selfDeclaredMadeForKids"].as_bool().or(b["status"]["madeForKids"].as_bool()).unwrap_or(false),
            audience_set: true,
            auto_start: b["contentDetails"]["enableAutoStart"].as_bool().unwrap_or(false),
            ..Default::default()
        })
    }
    /// Puts the form's details on a scheduled broadcast: title, category, description,
    /// visibility, audience, starting with the encoder, and the thumbnail when one is chosen.
    pub(super) fn apply_scheduled(&self, id: &str, draft: &Draft, client: &Client, token: &Token) -> Result<()> {
        draft.body()?;
        let v = json(self.yt(client, token, reqwest::Method::GET, "liveBroadcasts").query(&[("part", "status,contentDetails"), ("id", id)]))?;
        let b = &v["items"][0];
        ensure!(b.is_object(), "That scheduled broadcast isn't on YouTube anymore");
        ensure!(!matches!(b["status"]["lifeCycleStatus"].as_str(), Some("complete" | "revoked")), "That scheduled broadcast has already ended");
        let video = json(self.yt(client, token, reqwest::Method::GET, "videos").query(&[("part", "snippet"), ("id", id)]))?;
        let body = updated_video(&video["items"][0], draft.title.trim(), &draft.category, Some(&draft.description))?;
        json(self.yt(client, token, reqwest::Method::PUT, "videos").query(&[("part", "snippet")]).json(&body))?;
        let status = &b["status"];
        if status["privacyStatus"].as_str() != Some(draft.privacy.as_str()) || status["selfDeclaredMadeForKids"].as_bool() != Some(draft.made_for_kids) {
            json(self.yt(client, token, reqwest::Method::PUT, "liveBroadcasts").query(&[("part", "status")])
                .json(&j!({"id": id, "status": {"privacyStatus": draft.privacy, "selfDeclaredMadeForKids": draft.made_for_kids}})))?;
        }
        if b["contentDetails"]["enableAutoStart"].as_bool() != Some(draft.auto_start) {
            // Settings left out of an update are reset, so the others are sent back as they are.
            let mut details = b["contentDetails"].clone();
            if let Some(d) = details.as_object_mut() {
                d.remove("boundStreamId");
                d.remove("boundStreamLastUpdateTimeMs");
                d.insert("enableAutoStart".into(), j!(draft.auto_start));
            }
            json(self.yt(client, token, reqwest::Method::PUT, "liveBroadcasts").query(&[("part", "contentDetails")]).json(&j!({"id": id, "contentDetails": details})))?;
        }
        if !draft.thumbnail.is_empty() {
            self.upload_thumbnail(id, &draft.thumbnail, client, token)?;
        }
        Ok(())
    }
    /// Going live on a scheduled broadcast: its details from the form, linked to your stream key
    /// (if it isn't linked to one), and its portrait twin along with it.
    pub(super) fn go_live_scheduled(&mut self, id: &str, draft: &Draft, client: &Client, token: &Token, tx: &mpsc::SyncSender<Event>) -> Result<()> {
        self.apply_scheduled(id, draft, client, token)?;
        self.select(id.to_owned(), client, token, tx)?;
        if self.bound_stream.is_empty() {
            let streams = self.streams(client, token)?;
            let stream = match (draft.stream.is_empty(), landscape_stream(&streams, &self.keys.0)) {
                (false, _) => draft.stream.clone(),
                (true, Some(stream)) => stream,
                (true, None) => self.reusable_stream(client, token)?,
            };
            self.bind_broadcast(id, &stream, client, token)?;
            self.select(id.to_owned(), client, token, tx)?;
        }
        if !self.pair.is_empty() {
            self.apply_scheduled(&self.pair, draft, client, token)?;
        }
        Ok(())
    }
    /// Several broadcasts can wait on one stream key, and YouTube picks which goes live. Going
    /// live, the other upcoming ones are unlinked from the selected broadcast's keys, so it's this one.
    pub(super) fn claim_stream_keys(&self, client: &Client, token: &Token, tx: &mpsc::SyncSender<Event>) -> Result<()> {
        ensure!(!self.broadcast.is_empty(), "Choose a YouTube broadcast first");
        let v = json(
            self.yt(client, token, reqwest::Method::GET, "liveBroadcasts")
                .query(&[("part", "id,snippet,status,contentDetails"), ("mine", "true"), ("broadcastType", "event"), ("maxResults", "50")]),
        )?;
        let items = v["items"].as_array().cloned().unwrap_or_default();
        let ours = [&self.broadcast, &self.pair];
        let mut unlinked = vec![];
        for id in competing(&items, &ours) {
            json(self.yt(client, token, reqwest::Method::POST, "liveBroadcasts/bind").query(&[("id", id.as_str()), ("part", "id,contentDetails")]))?;
            unlinked.push(items.iter().find(|b| b["id"].as_str() == Some(id.as_str())).and_then(|b| b["snippet"]["title"].as_str()).unwrap_or("").to_owned());
        }
        if !unlinked.is_empty() {
            let _ = tx.send(Event::Notice(format!(
                "Unlinked {} other upcoming YouTube broadcast{} from your stream key so yours goes live: {}. They're still in YouTube Studio.",
                unlinked.len(), if unlinked.len() == 1 { "" } else { "s" }, unlinked.join(", ")
            )));
        }
        Ok(())
    }
}
/// Upcoming scheduled broadcasts, soonest first, to go live on instead of making a new one.
pub(super) fn scheduled(v: &Value) -> Vec<Choice> {
    let mut items: Vec<&Value> = v["items"].as_array().into_iter().flatten()
        .filter(|b| matches!(b["status"]["lifeCycleStatus"].as_str(), Some("created" | "ready")))
        .filter(|b| b["snippet"]["isDefaultBroadcast"].as_bool() != Some(true))
        .collect();
    items.sort_by_key(|b| b["snippet"]["scheduledStartTime"].as_str().unwrap_or("").to_owned());
    items.iter().filter_map(|b| {
        let when = b["snippet"]["scheduledStartTime"].as_str().and_then(|t| gst::glib::DateTime::from_iso8601(t, None).ok()).and_then(|t| t.to_local().ok()).and_then(|t| t.format("%a %b %-d, %-I:%M %p").ok());
        let title = b["snippet"]["title"].as_str()?;
        Some(Choice { id: b["id"].as_str()?.into(), name: match when { Some(when) => format!("{title} · {when}"), None => title.into() }, ..Default::default() })
    }).collect()
}
/// The upcoming broadcasts sharing a stream key with ours (not live, not ours), by id.
fn competing(items: &[Value], ours: &[&String]) -> Vec<String> {
    let mine = |b: &&Value| b["id"].as_str().is_some_and(|id| ours.iter().any(|o| !o.is_empty() && o.as_str() == id));
    let keys: Vec<&str> = items.iter().filter(mine).filter_map(|b| b["contentDetails"]["boundStreamId"].as_str()).filter(|s| !s.is_empty()).collect();
    items.iter()
        .filter(|b| !mine(b))
        .filter(|b| matches!(b["status"]["lifeCycleStatus"].as_str(), Some("created" | "ready")))
        .filter(|b| b["contentDetails"]["boundStreamId"].as_str().is_some_and(|s| keys.contains(&s)))
        .filter_map(|b| b["id"].as_str().map(Into::into))
        .collect()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn creation_is_explicit_and_validated() {
        let mut d = Draft {
            title: "Test".into(),
            ..Default::default()
        };
        assert!(d.body().is_err());
        d.audience_set = true;
        let b = d.body().unwrap();
        // It's made as you go live, so it goes live with the encoder, already public.
        assert_eq!(b["contentDetails"]["enableAutoStart"], true);
        assert_eq!(b["status"]["privacyStatus"], "public");
        d.privacy = "unlisted".into();
        assert_eq!(d.body().unwrap()["status"]["privacyStatus"], "unlisted");
        d.schedule = "2099-02-31 13:00".into();
        assert!(d.body().is_err());
    }
    #[test]
    fn schedule_rejects_invalid_dates_and_keeps_utc_output() {
        assert!(scheduled_time("").unwrap().ends_with('Z'));
        for bad in ["2099-02-31 13:00", "2099-13-01 13:00", "2001-01-01 13:00", "2099-02-28 25:00", "2099-02-28 13:00extra", "💥💥💥💥"] {
            assert!(scheduled_time(bad).is_err(), "accepted {bad}");
        }
        assert!(scheduled_time("2099-02-28 13:00").unwrap().ends_with('Z'));
    }
    #[test]
    fn new_broadcasts_reuse_a_stream_key() {
        let key = |id: &str, name: &str, title: &str, default: bool| j!({"id":id,"snippet":{"title":title,"isDefaultStream":default},"cdn":{"ingestionInfo":{"streamName":name}}});
        let streams = [key("a", "aaaa", "Old", false), key("d", "dddd", "Default stream key", true), key("r", "rrrr", REUSABLE_STREAM, false)];
        assert_eq!(landscape_stream(&streams, "aaaa").as_deref(), Some("a"));
        assert_eq!(landscape_stream(&streams, " ").as_deref(), Some("d"));
        assert_eq!(landscape_stream(&streams[..1], "zzzz"), None);
        assert_eq!(landscape_stream(&[streams[0].clone(), streams[2].clone()], "").as_deref(), Some("r"));
        assert_eq!(stream_with_key(&streams, "dddd").as_deref(), Some("d"));
        assert_eq!(stream_with_key(&streams, ""), None);
    }
    #[test]
    fn going_live_unlinks_only_upcoming_broadcasts_on_our_keys() {
        let b = |id: &str, stream: &str, state: &str| j!({"id":id,"status":{"lifeCycleStatus":state},"contentDetails":{"boundStreamId":stream}});
        let items = [b("mine", "k", "ready"), b("twin", "p", "ready"), b("old", "k", "ready"), b("made", "p", "created"), b("live", "k", "live"), b("done", "k", "complete"), b("other", "x", "ready"), b("loose", "", "created")];
        let (mine, twin) = ("mine".to_owned(), "twin".to_owned());
        assert_eq!(competing(&items, &[&mine, &twin]), ["old", "made"]);
        assert_eq!(competing(&items, &[&mine, &String::new()]), ["old"]);
    }
    #[test]
    fn scheduled_broadcasts_are_upcoming_ones_soonest_first() {
        let b = |id: &str, state: &str, when: &str, default: bool| j!({"id":id,"status":{"lifeCycleStatus":state},"snippet":{"title":id,"scheduledStartTime":when,"isDefaultBroadcast":default}});
        let v = j!({"items":[b("later", "ready", "2099-01-02T20:00:00Z", false), b("live", "live", "2099-01-01T20:00:00Z", false), b("soon", "created", "2099-01-01T20:00:00Z", false), b("done", "complete", "2001-01-01T20:00:00Z", false), b("stream now", "ready", "2001-01-01T20:00:00Z", true)]});
        let ids: Vec<_> = scheduled(&v).into_iter().map(|c| c.id).collect();
        assert_eq!(ids, ["soon", "later"]);
        assert!(scheduled(&v)[0].name.starts_with("soon · "));
    }
    #[test]
    fn thumbnail_checks_content_not_extension() {
        let p = std::env::temp_dir().join(format!("badthumb-{}.jpg", std::process::id()));
        std::fs::write(&p, b"not an image").unwrap();
        assert!(thumbnail_bytes(p.to_str().unwrap()).is_err());
        let _ = std::fs::remove_file(p);
        // A WebP becomes a JPEG YouTube takes.
        let webp = std::env::temp_dir().join(format!("thumb-{}.webp", std::process::id()));
        image::RgbaImage::from_pixel(64, 36, image::Rgba([200, 40, 40, 255])).save(&webp).unwrap();
        let (bytes, mime) = thumbnail_bytes(webp.to_str().unwrap()).unwrap();
        assert_eq!((mime, image::guess_format(&bytes).unwrap()), ("image/jpeg", image::ImageFormat::Jpeg));
        let _ = std::fs::remove_file(webp);
    }
}
