-- 017_titles.sql: short human title + one-sentence summary per intent (agent- or heuristic-written, or caller-supplied)
ALTER TABLE intents ADD COLUMN title TEXT;
ALTER TABLE intents ADD COLUMN summary TEXT;
ALTER TABLE intents ADD COLUMN title_source TEXT;
