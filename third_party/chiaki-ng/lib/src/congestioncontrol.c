// SPDX-License-Identifier: LicenseRef-AGPL-3.0-only-OpenSSL

#include <chiaki/congestioncontrol.h>

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define CONGESTION_CONTROL_INTERVAL_MS 200

/**
 * Oviora test runs only: OVIORA_TEST_REPORT_LOSS="<percent>,<from s>,<to s>[;<percent>,<from s>,<to s>...]" (up to 8
 * windows) reports that much packet loss to the console between those seconds of the stream (the reported numbers
 * only: nothing is dropped here), to see how the console and the picture follow a weak line. Several windows in turn
 * tell the console's reaction from a scene that merely turned still.
 */
#define TEST_LOSS_WINDOWS 8
typedef struct { double share; unsigned from_ticks, to_ticks; } TestLossWindow;
typedef struct { TestLossWindow w[TEST_LOSS_WINDOWS]; unsigned count; } TestLoss;

static TestLoss test_loss_read(void)
{
	TestLoss t = { 0 };
	const char *v = getenv("OVIORA_TEST_REPORT_LOSS");
	while(v && *v && t.count < TEST_LOSS_WINDOWS)
	{
		double pct = 0, from = 0, to = 0;
		if(sscanf(v, "%lf,%lf,%lf", &pct, &from, &to) == 3 && pct > 0 && pct <= 90 && to > from && from >= 0)
		{
			TestLossWindow *w = &t.w[t.count++];
			w->share = pct / 100.0;
			w->from_ticks = (unsigned)(from * 1000 / CONGESTION_CONTROL_INTERVAL_MS);
			w->to_ticks = (unsigned)(to * 1000 / CONGESTION_CONTROL_INTERVAL_MS);
		}
		v = strchr(v, ';');
		if(v)
			v++;
	}
	return t;
}

static double test_loss_at(const TestLoss *t, unsigned tick)
{
	for(unsigned i = 0; i < t->count; i++)
		if(tick >= t->w[i].from_ticks && tick < t->w[i].to_ticks)
			return t->w[i].share;
	return 0;
}

static void *congestion_control_thread_func(void *user)
{
	ChiakiCongestionControl *control = user;
	chiaki_thread_set_affinity(CHIAKI_THREAD_NAME_CONGESTION);

	ChiakiErrorCode err = chiaki_bool_pred_cond_lock(&control->stop_cond);
	if(err != CHIAKI_ERR_SUCCESS)
		return NULL;
	const TestLoss test_loss = test_loss_read();
	unsigned tick = 0;
	for(unsigned i = 0; i < test_loss.count; i++)
		CHIAKI_LOGW(control->takion->log, "Test: reporting %.0f%% packet loss to the console from %us to %us",
			test_loss.w[i].share * 100.0, test_loss.w[i].from_ticks * CONGESTION_CONTROL_INTERVAL_MS / 1000,
			test_loss.w[i].to_ticks * CONGESTION_CONTROL_INTERVAL_MS / 1000);

	while(true)
	{
		err = chiaki_bool_pred_cond_timedwait(&control->stop_cond, CONGESTION_CONTROL_INTERVAL_MS);
		if(err != CHIAKI_ERR_TIMEOUT)
			break;

		uint64_t received;
		uint64_t lost;
		chiaki_packet_stats_get(control->stats, true, &received, &lost);
		ChiakiTakionCongestionPacket packet = { 0 };
		uint64_t total = received + lost;
		control->packet_loss = total > 0 ? (double)lost / total : 0;
		if(control->packet_loss > control->packet_loss_max)
		{
			CHIAKI_LOGD(control->takion->log, "Clamping reported packet loss: measured=%.1f%% reported_max=%.1f%%",
				control->packet_loss * 100.0, control->packet_loss_max * 100.0);
			lost = total * control->packet_loss_max;
			received = total - lost;
		}
		// Oviora: the loss of the line after us (a browser behind the web gateway) when it is the larger one
		const double downstream = control->downstream_loss_permille / 1000.0;
		if(downstream > 0 && total > 0)
		{
			const double share = downstream < control->packet_loss_max ? downstream : control->packet_loss_max;
			if((double)lost < total * share)
			{
				lost = (uint64_t)(total * share);
				received = total - lost;
			}
		}
		tick++;
		const double test_share = test_loss_at(&test_loss, tick);
		if(test_share > 0 && total > 0)
		{
			lost = (uint64_t)(total * test_share);
			received = total - lost;
		}
		packet.received = (uint16_t)received;
		packet.lost = (uint16_t)lost;
		CHIAKI_LOGV(control->takion->log, "Sending Congestion Control Packet, received: %u, lost: %u",
			(unsigned int)packet.received, (unsigned int)packet.lost);
		chiaki_takion_send_congestion(control->takion, &packet);
	}

	chiaki_bool_pred_cond_unlock(&control->stop_cond);
	return NULL;
}

CHIAKI_EXPORT ChiakiErrorCode chiaki_congestion_control_start(ChiakiCongestionControl *control, ChiakiTakion *takion, ChiakiPacketStats *stats, double packet_loss_max)
{
	control->takion = takion;
	control->stats = stats;
	control->packet_loss_max = packet_loss_max;
	control->packet_loss = 0;
	control->downstream_loss_permille = 0;

	ChiakiErrorCode err = chiaki_bool_pred_cond_init(&control->stop_cond);
	if(err != CHIAKI_ERR_SUCCESS)
		return err;

	err = chiaki_thread_create(&control->thread, congestion_control_thread_func, control);
	if(err != CHIAKI_ERR_SUCCESS)
	{
		chiaki_bool_pred_cond_fini(&control->stop_cond);
		return err;
	}

	chiaki_thread_set_name(&control->thread, "Chiaki Congestion Control");

	return CHIAKI_ERR_SUCCESS;
}

CHIAKI_EXPORT ChiakiErrorCode chiaki_congestion_control_stop(ChiakiCongestionControl *control)
{
	ChiakiErrorCode err = chiaki_bool_pred_cond_signal(&control->stop_cond);
	if(err != CHIAKI_ERR_SUCCESS)
		return err;

	err = chiaki_thread_join(&control->thread, NULL);
	if(err != CHIAKI_ERR_SUCCESS)
		return err;
	control->thread.thread = 0;

	return chiaki_bool_pred_cond_fini(&control->stop_cond);
}
