ALTER TABLE `codemode_repl_session` ADD `metadata` text;
--> statement-breakpoint
ALTER TABLE `codemode_repl_session` DROP COLUMN `mode_key`;
--> statement-breakpoint
ALTER TABLE `codemode_repl_session` DROP COLUMN `binding_names`;
