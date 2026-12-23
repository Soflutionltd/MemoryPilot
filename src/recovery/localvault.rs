struct Hub(Child);
impl Drop for Hub {
    fn drop(&mut self) {
        self.0.stdin.take();
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Hub {
    fn request(&mut self, method: &str, params: Value, id: u64) -> Fallible<Value> {
        let mut body = json!({"jsonrpc":"2.0","method":method,"params":params});
        if id != 0 {
            body["id"] = json!(id);
        }
        let input = self.0.stdin.as_mut().ok_or("Hub input unavailable")?;
        writeln!(input, "{body}")?;
        input.flush()?;
        if id == 0 {
            return Ok(Value::Null);
        }
        let mut output = BufReader::new(self.0.stdout.as_mut().ok_or("Hub output unavailable")?);
        loop {
            let mut line = Zeroizing::new(String::new());
            if output.by_ref().take(2_000_000).read_line(&mut line)? == 0 {
                return Err("Hub closed".into());
            }
            let mut response: Value = serde_json::from_str(&line)?;
            if response["id"] == id {
                if response.get("error").is_some() {
                    return Err("Hub refused".into());
                }
                return Ok(response["result"].take());
            }
        }
    }

    fn vault(&mut self, tool: &str, args: Value, id: u64) -> Fallible<Value> {
        let mut response=self.request("tools/call",json!({"name":"mcphub_call","arguments":{"server":"localvault","tool":tool,"arguments":args,"bypass_cache":true}}),id)?;
        if response["isError"] == true {
            return Err("Vault refused".into());
        }
        let Value::String(raw) = response["content"][0]["text"].take() else {
            return Err("Missing vault response".into());
        };
        let record: Value = serde_json::from_str(&Zeroizing::new(raw))?;
        if record["ok"] != true {
            return Err("Vault unavailable".into());
        }
        Ok(record)
    }
}

fn matches_item(items: &Value, reference: &Value) -> bool {
    let Some([item]) = items.as_array().map(Vec::as_slice) else {
        return false;
    };
    ["account_id", "vault_id", "id", "title"].iter().all(|key| {
        reference[*key].as_str().is_some_and(|s| !s.is_empty()) && reference[*key] == item[*key]
    }) && item["has_password"] == true
        && item["archived"] == false
        && item["deleted"] == false
}

impl Hub {
    fn connect(home: &Path, client: &str) -> Fallible<Self> {
        let program = home.join(".local/bin/McpHub");
        if !Command::new("/usr/bin/codesign").args(["--verify","--strict",r#"-R=anchor apple generic and identifier "com.soflution.mcphub" and certificate leaf[subject.OU] = "TB8CC687M3""#]).arg(&program).status()?.success(){return Err("Invalid signature".into());}
        let mut hub = Hub(Command::new(program)
            .arg("stdio")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?);
        hub.request("initialize",json!({"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":client,"version":"1"}}),1)?;
        hub.request("notifications/initialized", json!({}), 0)?;
        Ok(hub)
    }
    fn password(&mut self, reference: &Value) -> Fallible<Zeroizing<String>> {
        let listing = self.vault("search_items", json!({"query":reference["title"]}), 2)?;
        // A locked vault answers a search with no item, not with an error.
        if listing["items"].as_array().is_some_and(Vec::is_empty) {
            return Err("LocalVault is locked or no longer holds the recovery item".into());
        }
        if !matches_item(&listing["items"], reference) {
            return Err("Incorrect vault identity".into());
        }
        let mut field = self.vault(
            "get_field",
            json!({"field":"password","item_id":reference["id"]}),
            3,
        )?;
        let Value::String(value) = field["value"].take() else {
            return Err("Missing password".into());
        };
        let value = Zeroizing::new(value);
        if field["item_id"] != reference["id"]
            || field["field"] != "password"
            || value.len() != 64
            || !value.bytes().all(|v| v.is_ascii_alphanumeric())
        {
            return Err("Incorrect key format".into());
        }
        Ok(value)
    }
}
