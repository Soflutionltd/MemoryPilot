-- Historical facts stay separate from the prompt and disappear on permanent erasure.
CREATE TABLE memory_revisions (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    memory_id TEXT NOT NULL,
    recorded_at TEXT NOT NULL,
    effective_at TEXT NOT NULL,
    kind TEXT NOT NULL,
    project TEXT,
    content TEXT NOT NULL,
    source TEXT NOT NULL,
    origin TEXT,
    status TEXT,
    successor TEXT,
    event TEXT NOT NULL
);
CREATE INDEX idx_revisions_memory_seq ON memory_revisions(memory_id,seq);
INSERT INTO memory_revisions(memory_id,recorded_at,effective_at,kind,project,content,source,origin,status,successor,event)
SELECT id,strftime('%Y-%m-%dT%H:%M:%fZ','now'),updated_at,kind,project,content,source,
       CASE WHEN json_valid(metadata) THEN json_extract(metadata,'$.origin.conversation_id') END,
       CASE WHEN json_valid(metadata) THEN json_extract(metadata,'$.status') END,
       CASE WHEN json_valid(metadata) THEN json_extract(metadata,'$.superseded_by') END,'baseline'
FROM memories WHERE kind NOT IN ('credential','transcript');
CREATE TRIGGER revision_insert AFTER INSERT ON memories
WHEN NEW.kind NOT IN ('credential','transcript')
BEGIN
    INSERT INTO memory_revisions(memory_id,recorded_at,effective_at,kind,project,content,source,origin,status,successor,event)
    VALUES(NEW.id,strftime('%Y-%m-%dT%H:%M:%fZ','now'),NEW.updated_at,NEW.kind,NEW.project,NEW.content,NEW.source,
           CASE WHEN json_valid(NEW.metadata) THEN json_extract(NEW.metadata,'$.origin.conversation_id') END,
           CASE WHEN json_valid(NEW.metadata) THEN json_extract(NEW.metadata,'$.status') END,
           CASE WHEN json_valid(NEW.metadata) THEN json_extract(NEW.metadata,'$.superseded_by') END,'recorded');
END;
CREATE TRIGGER revision_update AFTER UPDATE OF content,kind,project,metadata ON memories
WHEN NEW.kind NOT IN ('credential','transcript') AND (
    NEW.content IS NOT OLD.content OR NEW.kind IS NOT OLD.kind OR NEW.project IS NOT OLD.project
    OR (CASE WHEN json_valid(NEW.metadata) THEN json_extract(NEW.metadata,'$.status','$.superseded_by') END)
    IS NOT (CASE WHEN json_valid(OLD.metadata) THEN json_extract(OLD.metadata,'$.status','$.superseded_by') END))
BEGIN
    INSERT INTO memory_revisions(memory_id,recorded_at,effective_at,kind,project,content,source,origin,status,successor,event)
    VALUES(NEW.id,strftime('%Y-%m-%dT%H:%M:%fZ','now'),NEW.updated_at,NEW.kind,NEW.project,NEW.content,NEW.source,
           CASE WHEN json_valid(NEW.metadata) AND json_extract(NEW.metadata,'$.origin') IS NOT
             (CASE WHEN json_valid(OLD.metadata) THEN json_extract(OLD.metadata,'$.origin') END)
             THEN json_extract(NEW.metadata,'$.origin.conversation_id') END,
           CASE WHEN json_valid(NEW.metadata) THEN json_extract(NEW.metadata,'$.status') END,
           CASE WHEN json_valid(NEW.metadata) THEN json_extract(NEW.metadata,'$.superseded_by') END,'changed');
END;
CREATE TRIGGER revision_protect AFTER UPDATE OF kind ON memories
WHEN NEW.kind IN ('credential','transcript') BEGIN
    DELETE FROM memory_revisions WHERE memory_id=NEW.id;
END;
CREATE TRIGGER revision_delete AFTER DELETE ON memories
WHEN NOT EXISTS(SELECT 1 FROM memories_archive WHERE id=OLD.id) BEGIN
    DELETE FROM memory_revisions WHERE memory_id=OLD.id;
END;
CREATE TRIGGER revision_purge AFTER DELETE ON memories_archive
WHEN NOT EXISTS(SELECT 1 FROM memories WHERE id=OLD.id) BEGIN
    DELETE FROM memory_revisions WHERE memory_id=OLD.id;
END;
