CREATE TABLE "cell_cores" (
	"cell_id" text NOT NULL,
	"environment_id" text NOT NULL,
	"state" smallint NOT NULL,
	"failures" integer NOT NULL,
	"resident_bytes" bigint NOT NULL,
	"cpu_micros" bigint NOT NULL,
	"disk_bytes" bigint NOT NULL,
	"upload_lag_bytes" bigint NOT NULL,
	"message" text NOT NULL,
	"exit_reason" smallint NOT NULL,
	"exit_time" timestamp with time zone,
	CONSTRAINT "cell_cores_cell_id_environment_id_pk" PRIMARY KEY("cell_id","environment_id")
);
--> statement-breakpoint
CREATE TABLE "cells" (
	"seq" bigserial NOT NULL,
	"id" text PRIMARY KEY NOT NULL,
	"machine_name" text NOT NULL,
	"machine_id" text DEFAULT '' NOT NULL,
	"memory_mib" integer NOT NULL,
	"cpus" integer NOT NULL,
	"state" text DEFAULT 'active' NOT NULL,
	"token" "bytea" NOT NULL,
	"token_hash" "bytea" NOT NULL,
	"revision" bigint DEFAULT 1 NOT NULL,
	"runner_endpoint" text DEFAULT '' NOT NULL,
	"instance_id" text DEFAULT '' NOT NULL,
	"version" text DEFAULT '' NOT NULL,
	"address" text DEFAULT '' NOT NULL,
	"enforcement" smallint DEFAULT 0 NOT NULL,
	"enforcement_message" text DEFAULT '' NOT NULL,
	"reported_revision" bigint DEFAULT 0 NOT NULL,
	"report_time" timestamp with time zone,
	"create_time" timestamp with time zone DEFAULT now() NOT NULL,
	CONSTRAINT "cells_seq_unique" UNIQUE("seq"),
	CONSTRAINT "cells_machine_name_unique" UNIQUE("machine_name"),
	CONSTRAINT "cells_token_hash_unique" UNIQUE("token_hash"),
	CONSTRAINT "cells_state" CHECK ("cells"."state" in ('active', 'draining'))
);
--> statement-breakpoint
ALTER TABLE "environments" ADD COLUMN "core_token" "bytea";--> statement-breakpoint
ALTER TABLE "environments" ADD COLUMN "cell_id" text;--> statement-breakpoint
ALTER TABLE "environments" ADD COLUMN "slot_port" integer;--> statement-breakpoint
ALTER TABLE "environments" ADD COLUMN "slot_uid" integer;--> statement-breakpoint
ALTER TABLE "environments" ADD COLUMN "core_running" boolean DEFAULT false NOT NULL;--> statement-breakpoint
ALTER TABLE "environments" ADD COLUMN "core_start" bigint DEFAULT 0 NOT NULL;--> statement-breakpoint
ALTER TABLE "environments" ADD COLUMN "memory_mib" integer DEFAULT 256 NOT NULL;--> statement-breakpoint
ALTER TABLE "environments" ADD COLUMN "disk_mib" integer DEFAULT 2048 NOT NULL;--> statement-breakpoint
ALTER TABLE "environments" ADD COLUMN "upload_kib_per_second" integer DEFAULT 4096 NOT NULL;--> statement-breakpoint
ALTER TABLE "cell_cores" ADD CONSTRAINT "cell_cores_cell_id_cells_id_fk" FOREIGN KEY ("cell_id") REFERENCES "public"."cells"("id") ON DELETE cascade ON UPDATE no action;--> statement-breakpoint
CREATE INDEX "cell_cores_environment" ON "cell_cores" USING btree ("environment_id");--> statement-breakpoint
ALTER TABLE "environments" ADD CONSTRAINT "environments_cell_id_cells_id_fk" FOREIGN KEY ("cell_id") REFERENCES "public"."cells"("id") ON DELETE no action ON UPDATE no action;--> statement-breakpoint
CREATE UNIQUE INDEX "environments_cell_port" ON "environments" USING btree ("cell_id","slot_port");--> statement-breakpoint
CREATE UNIQUE INDEX "environments_cell_uid" ON "environments" USING btree ("cell_id","slot_uid");--> statement-breakpoint
ALTER TABLE "environments" DROP COLUMN "machine_id";--> statement-breakpoint
ALTER TABLE "environments" DROP COLUMN "machine_addresses";--> statement-breakpoint
ALTER TABLE "environments" DROP COLUMN "machine_token";--> statement-breakpoint
ALTER TABLE "environments" ADD CONSTRAINT "environments_slot" CHECK (("environments"."cell_id" is null) = ("environments"."slot_port" is null) and ("environments"."cell_id" is null) = ("environments"."slot_uid" is null));