DROP TABLE "blocked_addresses" CASCADE;--> statement-breakpoint
ALTER TABLE "environments" ADD COLUMN "serving" boolean DEFAULT false NOT NULL;--> statement-breakpoint
ALTER TABLE "environments" DROP COLUMN "gateway_addresses";