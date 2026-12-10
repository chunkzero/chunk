ALTER TABLE "cell_cores" ADD COLUMN "exit_code" integer;--> statement-breakpoint
ALTER TABLE "cell_cores" ADD COLUMN "slot_port" integer DEFAULT 0 NOT NULL;--> statement-breakpoint
-- Existing cells keep a large disk and no image, so they drain onto cells on the configured one.
ALTER TABLE "cells" ADD COLUMN "disk_mib" integer DEFAULT 32768 NOT NULL;--> statement-breakpoint
ALTER TABLE "cells" ALTER COLUMN "disk_mib" DROP DEFAULT;--> statement-breakpoint
ALTER TABLE "cells" ADD COLUMN "image" text DEFAULT '' NOT NULL;--> statement-breakpoint
ALTER TABLE "cells" ALTER COLUMN "image" DROP DEFAULT;--> statement-breakpoint
ALTER TABLE "cells" ADD COLUMN "drain_deadline" timestamp with time zone;--> statement-breakpoint
ALTER TABLE "environments" ADD COLUMN "core_stop_time" timestamp with time zone;
