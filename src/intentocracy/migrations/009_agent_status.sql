-- healthy | unhealthy | unsupported | quota_unavailable | temporarily_failed | not_installed
ALTER TABLE agents ADD COLUMN status TEXT NOT NULL DEFAULT 'unhealthy';
ALTER TABLE agents ADD COLUMN status_reason TEXT;
ALTER TABLE agents ADD COLUMN status_at TEXT;
UPDATE agents SET status = CASE WHEN healthy=1 THEN 'healthy' ELSE 'unhealthy' END,
                  status_reason = CASE WHEN healthy=1 THEN 'legacy: healthy' ELSE 'legacy: unhealthy' END;
