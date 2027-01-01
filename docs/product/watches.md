---
layout: doc
title: Kyomi Watch - Autonomous Data Monitoring
description: Set up AI-powered alerts and scheduled reports that watch your data 24/7
---

# Kyomi Watch

Kyomi Watch is your autonomous data monitoring system. Instead of manually checking dashboards, let AI watch your metrics and alert you when something matters.

## Two Monitoring Modes

### Alert Mode (Conditional)
The AI analyzes your data on schedule and only notifies you when conditions are met.

**Examples:**
- "Alert me if daily revenue drops more than 10% compared to last week"
- "Notify me when error rate exceeds 5%"
- "Watch for unusual spikes in customer churn"

### Report Mode (Scheduled)
Receive a summary on every scheduled run, regardless of what the data shows.

**Examples:**
- "Send me a daily revenue breakdown by region every morning at 9 AM"
- "Weekly user engagement summary every Monday"
- "End-of-month financial report on the 1st"

## Creating a Watch

1. Click **Create Watch** in the Watches section
2. Describe what you want to monitor in plain English
3. The AI explores your data catalog to understand available metrics
4. Review the preview card showing your watch configuration
5. Confirm to activate—your watch starts running on schedule

![Creating a watch](/images/docs/watch-creation-sidebar.png)

## Running Watches on a Cheaper Model or Batch API (self-hosted)

Self-hosted workspace admins can point watches at their own provider, model or API key, and optionally run them on the provider's batch API at about half the price, under **Settings → AI → Advanced → Separate AI for watches**. Instance operators can set the same options with the `LLM_WATCH_*` environment variables.

Batch mode (Anthropic and OpenRouter) trades latency for cost: a run takes minutes to an hour or more, and each step of a run waits for its own batch. It is off by default and works for both alert and report watches. Kyomi protects your schedule: a watch whose next run is sooner than the configured batch window runs that occurrence in realtime, a batch that has not finished before the next run is due is cancelled and the run completes in realtime, and **Run now** always runs in realtime. While a batch is pending the run shows as "Waiting on batch", and each run records its provider, model, mode and token usage.

## When a Watch Fails

If a scheduled run fails, for example because a data source is briefly unavailable, Kyomi tries once more 5 minutes later. If the watch's own next scheduled run is sooner than that, that run is the second try instead.

If the second try also fails, Kyomi emails the person who created the watch. The email names the watch, shows when it ran in the watch's own timezone, gives the reason in plain words, and links to the failed run. Both alert and report watches follow the same rule. A watch that keeps failing sends only one failure email: further failed runs stay quiet until a run succeeds, and then a later failure can email again. A run that works and finds nothing to report still sends nothing.

**Run now** never tries again and never sends this email; you are there and see the result directly. A disabled or deleted watch, or a workspace whose plan has lapsed, does not get a second try or a failure email. Every failed run still appears in the watch's run history, including when the server has no email set up.

## Schedule Timezones

Schedules use five cron fields: minute, hour, day of month, month and weekday (0 or 7 is Sunday; 1 is Monday). Choose a named IANA timezone such as `Australia/Sydney` to keep a recurring schedule at the same local time through daylight saving changes. Monday at 09:00 Sydney is `0 9 * * 1` with `Australia/Sydney`: Sunday 23:00 UTC in winter and Sunday 22:00 UTC in summer.

The editor and next execution preview show the saved timezone, including when you edit from a browser in another timezone. The preview includes the next actual local and UTC execution dates. Changing the timezone keeps the cron wall time and recalculates the next execution. Missing local times during a daylight saving jump are skipped; repeated local times run once at their first occurrence.

Existing watches and schedules without a timezone retain UTC semantics. Choose `UTC` for a schedule that must fire at a fixed UTC time. A timezone mentioned only in a report's prompt does not change its schedule or set query date boundaries.

## Notification Channels

### Slack
- Alerts posted to any channel you choose
- Per-watch channel configuration
- Rich formatting with key metrics highlighted

### Email
- Multiple recipients supported
- HTML and plain text versions
- Configure per-watch

### Push notifications

A watch alert or report can appear as a notification on your computer or phone, even with every Kyomi tab closed. Turn it on for each device you want:

1. Open **Settings → Profile** on that device.
2. In the **Push Notifications** card, click **Enable** and allow notifications when the browser asks.

The card says **Enabled on this device** once Kyomi has saved the device. It lists every device you have enabled, and you can remove any of them there. The notification shows the watch name and the short summary of the alert, which may be visible on a locked screen. Clicking it opens the alert in Kyomi, switching to the alert's workspace if you are still a member.

**iPhone and iPad:** first add Kyomi to your Home Screen (tap the Share button, then **Add to Home Screen**), open it from there, and enable push notifications inside that app. Safari on iOS only offers notifications to Home Screen apps.

**How to stop them.** A session that has only gone idle keeps its alerts, so they still reach you when you have not opened Kyomi for a while. To stop alerts on a device:

- click **Disable** in the card on that device, or **Remove** next to it from any device;
- sign out of Kyomi on that device, or end its session under **Settings → Security** (logging out of all devices stops every device). Changing sign-in through account recovery does the same.

If someone else signs in to Kyomi in the same browser, the browser stops receiving your alerts.

If your Kyomi server has no push notification keys configured, the card says so. Self-hosted operators set `VAPID_PRIVATE_KEY` and `VAPID_CONTACT`.

Push notifications need a browser that supports web push, and Kyomi delivers through the browser maker's push service, so the server must be able to reach it over the internet.

### In-App
- Alerts appear in your Kyomi inbox
- Unread badges in sidebar
- Click to investigate further in chat

## Investigating Alerts

When an alert fires, you can:
1. View the full analysis and SQL queries used
2. Click "Investigate" to continue the conversation in chat
3. Ask follow-up questions with full context preserved

![Investigating an alert](/images/docs/alert-investigate.png)
