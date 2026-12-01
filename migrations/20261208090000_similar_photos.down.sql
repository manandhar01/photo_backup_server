drop table if exists similar_dismissals;

alter table media_metadata
    drop column dhash_checked_at,
    drop column dhash;
