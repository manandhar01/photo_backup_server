-- One account per email address, whatever its letter case.
DO $$
DECLARE
    clashes text;
BEGIN
    SELECT string_agg(ids, '; ') INTO clashes
    FROM (
        SELECT string_agg(id::text, ', ' ORDER BY id) AS ids
        FROM users
        GROUP BY lower(email)
        HAVING count(*) > 1
        ORDER BY min(id)
    ) AS groups;

    IF clashes IS NOT NULL THEN
        RAISE EXCEPTION 'some accounts have emails that differ only in letter case. Nothing was changed. Change the email of all but one in each group, then start again. Ids in the users table: %', clashes;
    END IF;
END
$$;

CREATE UNIQUE INDEX users_email_lower_key ON users (lower(email));
