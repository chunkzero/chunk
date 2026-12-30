CREATE TABLE "metric_points" (
	"series_id" bigint NOT NULL,
	"step" integer NOT NULL,
	"time" timestamp with time zone NOT NULL,
	"count" integer NOT NULL,
	"sum" double precision NOT NULL,
	"max" double precision NOT NULL,
	"last_time" timestamp with time zone NOT NULL,
	CONSTRAINT "metric_points_series_id_step_time_pk" PRIMARY KEY("series_id","step","time")
);
--> statement-breakpoint
CREATE TABLE "metric_series" (
	"id" bigserial PRIMARY KEY NOT NULL,
	"environment_id" text,
	"cell_id" text,
	"instance_id" text NOT NULL,
	"name" text NOT NULL,
	"labels" jsonb NOT NULL,
	"create_time" timestamp with time zone DEFAULT now() NOT NULL,
	CONSTRAINT "metric_series_identity" UNIQUE NULLS NOT DISTINCT("environment_id","cell_id","name","instance_id","labels"),
	CONSTRAINT "metric_series_subject" CHECK (num_nonnulls("metric_series"."environment_id", "metric_series"."cell_id") = 1)
);
--> statement-breakpoint
ALTER TABLE "metric_samples" DISABLE ROW LEVEL SECURITY;--> statement-breakpoint
DROP TABLE "metric_samples" CASCADE;--> statement-breakpoint
ALTER TABLE "deployments" ADD COLUMN "source" jsonb;--> statement-breakpoint
ALTER TABLE "deployments" ADD COLUMN "creator" text DEFAULT '' NOT NULL;--> statement-breakpoint
ALTER TABLE "metric_points" ADD CONSTRAINT "metric_points_series_id_metric_series_id_fk" FOREIGN KEY ("series_id") REFERENCES "public"."metric_series"("id") ON DELETE cascade ON UPDATE no action;--> statement-breakpoint
ALTER TABLE "metric_series" ADD CONSTRAINT "metric_series_environment_id_environments_id_fk" FOREIGN KEY ("environment_id") REFERENCES "public"."environments"("id") ON DELETE cascade ON UPDATE no action;--> statement-breakpoint
ALTER TABLE "metric_series" ADD CONSTRAINT "metric_series_cell_id_cells_id_fk" FOREIGN KEY ("cell_id") REFERENCES "public"."cells"("id") ON DELETE cascade ON UPDATE no action;--> statement-breakpoint
CREATE INDEX "metric_points_age" ON "metric_points" USING btree ("step","time");--> statement-breakpoint
CREATE INDEX "metric_series_cell" ON "metric_series" USING btree ("cell_id","name");--> statement-breakpoint
CREATE INDEX "log_entries_problems" ON "log_entries" USING btree ("environment_id","seq") WHERE "log_entries"."severity" >= 3;