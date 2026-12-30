// libaribtlv の解析結果を、Rust へ渡す平らなレコードにする(src/mmt_si/mod.rs と対)。
// C++20 が必要。例外は extern "C" の外へ出さない。
#include "compressed_ip_parser.hpp"
#include <aribtlv/hlg_sdr_tone_mapping.hpp>

#include <algorithm>
#include <map>
#include <string>
#include <vector>

using namespace aribtlv;

typedef void (*mmtsi_callback)(void* opaque, int kind, const uint8_t* data, size_t size);

namespace {

struct Writer {
	std::vector<uint8_t> b;
	void u8(unsigned v) { b.push_back(static_cast<uint8_t>(v)); }
	void u16(unsigned v) { u8(v); u8(v >> 8); }
	void u32(uint32_t v) { u16(v); u16(v >> 16); }
	void i64(int64_t v) { u32(static_cast<uint32_t>(v)); u32(static_cast<uint32_t>(static_cast<uint64_t>(v) >> 32)); }
	void bytes(const void* p, size_t n) {
		u32(static_cast<uint32_t>(n));
		b.insert(b.end(), static_cast<const uint8_t*>(p), static_cast<const uint8_t*>(p) + n);
	}
	void str(const std::string& s) { bytes(s.data(), s.size()); }
};

enum { KIND_SDT = 1, KIND_EIT = 2, KIND_TOT = 3, KIND_NIT = 4, KIND_MPT = 5, KIND_UNIT = 6 };

unsigned Read16(const uint8_t* p) { return p[0] << 8 | p[1]; }

// 記述子のループ。長さのバイト数はタグの範囲で変わる(STD-B60)
template<class F>
void ForEachDescriptor(const uint8_t* p, size_t size, F f) {
	for (size_t i = 0; i + 3 <= size;) {
		unsigned tag = Read16(p + i);
		size_t lenSize = tag <= 0x3FFF || (tag >= 0x8000 && tag <= 0xEFFF) ? 1 : tag <= 0x6FFF || tag >= 0xF000 ? 2 : 4;
		if (i + 2 + lenSize > size) break;
		size_t len = 0;
		for (size_t k = 0; k < lenSize; k++) len = len << 8 | p[i + 2 + k];
		i += 2 + lenSize;
		if (len > size - i) break;
		f(tag, p + i, len);
		i += len;
	}
}

// libaribtlv が取り出さない記述子(映像コンポーネント、イベントグループ)
struct Extra {
	std::vector<std::vector<uint8_t>> videos, groups;
};

std::map<unsigned, Extra> ReadExtras(const uint8_t* s, size_t size) {
	std::map<unsigned, Extra> r;
	size_t end = std::min<size_t>(size, 3 + (Read16(s + 1) & 0x0FFF));
	if (end < 18) return r;
	end -= 4; // CRC
	for (size_t i = 14; i + 12 <= end;) {
		unsigned eventID = Read16(s + i);
		size_t loopLen = Read16(s + i + 10) & 0x0FFF;
		i += 12;
		if (loopLen > end - i) break;
		Extra& x = r[eventID];
		ForEachDescriptor(s + i, loopLen, [&x](unsigned tag, const uint8_t* p, size_t len) {
			if (tag == 0x8010 && len >= 8) x.videos.emplace_back(p, p + len);
			else if (tag == 0x800C && len >= 1) x.groups.emplace_back(p, p + len);
		});
		i += loopLen;
	}
	return r;
}

struct Parser {
	Parser(mmtsi_callback cb_, void* opaque_)
		: cb(cb_), opaque(opaque_),
		  ip(limits,
		     [](ServiceInfo) {},
		     [this](TrackInfo info) { return this->TrackID(info); },
		     [this](detail::TimedAccessUnit u) { this->OnUnit(u); },
		     [](ApplicationServiceInfo) {},
		     [](LayoutConfiguration) {},
		     [](DataAssetInfo) {},
		     [](DataUnit) {},
		     [this](SignallingMessage m) { this->OnMessage(m); },
		     [this](EventInfo e) { this->events.push_back(std::move(e)); },
		     [this](MhSdtSnapshot s) { this->OnSdt(s); },
		     [this](MhTotInfo t) { Writer w; w.i64(t.time_unix_milliseconds); this->Emit(KIND_TOT, w); },
		     [](StreamEvent) {},
		     [](ViewerParticipationNotification) {},
		     [](ApplicationInfo) {},
		     [this](MptSnapshot s) { this->OnMpt(s); },
		     [](MhAitSnapshot) {},
		     [](DataTransmissionTable) {},
		     [](DataDirectoryTable) {},
		     [](DataAssetManagementTable) {},
		     [](IpDataFlow) {},
		     [](TransportNtpClock) {},
		     [this](TlvNetworkInformation n) { this->OnNit(n); },
		     [](AddressMap) {},
		     [](RawSignallingTable) {},
		     [](UnknownDescriptor) {},
		     [](ErrorCode, std::uint64_t, bool, std::string) {}),
		  tlv(limits,
		      [this](const detail::TlvPacketView& packet) { this->ip.consume(packet); },
		      [this](std::uint64_t) { this->events.clear(); },
		      [](ErrorCode, std::uint64_t, bool, std::string) {}) {}

	void Emit(int kind, const Writer& w) { cb(opaque, kind, w.b.data(), w.b.size()); }

	uint64_t TrackID(const TrackInfo& info) {
		return trackIDs.emplace(std::make_pair(info.context_id, info.packet_id), trackIDs.size() + 1).first->second;
	}

	// メッセージの解析後に呼ばれる。MH-EIT のイベントはその直前に EventInfo として届いている
	void OnMessage(const SignallingMessage& message) {
		// M2 セクションメッセージ: message_id(2) version(1) length(2) セクション
		const std::vector<uint8_t>& d = message.data;
		if (message.message_id == 0x8000 && d.size() >= 5 + 18 && d[5] >= 0x8B && d[5] <= 0x9B && (d[10] & 0x01)) {
			const uint8_t* s = d.data() + 5;
			const std::map<unsigned, Extra> extras = ReadExtras(s, d.size() - 5);
			Writer w;
			w.u8(s[0]);
			w.u8((s[5] >> 1) & 0x1F);
			w.u8(s[6]);
			w.u8(s[7]);
			w.u16(Read16(s + 3));  // service_id
			w.u16(Read16(s + 8));  // tlv_stream_id
			w.u16(Read16(s + 10)); // original_network_id
			w.u8(s[12]);
			w.u8(s[13]);
			w.u16(static_cast<unsigned>(events.size()));
			for (const EventInfo& e : events) {
				auto x = extras.find(e.event_id);
				WriteEvent(w, e, x == extras.end() ? Extra() : x->second);
			}
			Emit(KIND_EIT, w);
		}
		events.clear();
	}

	static void WriteEvent(Writer& w, const EventInfo& e, const Extra& x) {
		w.u16(e.event_id);
		w.u8(e.start_time_unix_milliseconds.has_value());
		w.i64(e.start_time_unix_milliseconds.value_or(0));
		w.u8(e.duration_seconds.has_value());
		w.u32(e.duration_seconds.value_or(0));
		w.u8(e.running_status);
		w.u8(e.free_ca_mode);
		w.str(e.language);
		w.str(e.title);
		w.str(e.description);
		w.str(e.extended_description);
		w.u16(static_cast<unsigned>(e.extended_items.size()));
		for (const ExtendedEventItem& item : e.extended_items) {
			w.str(item.description);
			w.str(item.value);
		}
		w.u8(static_cast<unsigned>(e.genres.size()));
		for (const ContentGenre& g : e.genres) {
			w.u8(g.level1); w.u8(g.level2); w.u8(g.user1); w.u8(g.user2);
		}
		w.u8(static_cast<unsigned>(e.audio_components.size()));
		for (const EventAudioComponent& c : e.audio_components) {
			w.u8(c.audio.component_type);
			w.u8(c.audio.component_tag);
			w.u8(c.audio.stream_type);
			w.u8(c.audio.simulcast_group_tag);
			w.u8((c.audio.es_multi_lingual ? 0x80 : 0) | (c.audio.main_component ? 0x40 : 0) |
			     (c.audio.quality_indicator & 3) << 4 | (c.audio.sampling_rate_code & 7) << 1 | 1);
			w.str(c.language);
			w.str(c.audio.secondary_language);
			w.str(c.text);
		}
		w.u8(static_cast<unsigned>(x.videos.size()));
		for (const auto& v : x.videos) w.bytes(v.data(), v.size());
		w.u8(static_cast<unsigned>(x.groups.size()));
		for (const auto& g : x.groups) w.bytes(g.data(), g.size());
	}

	// 映像と音声を使うときだけ MPT とアクセスユニットを渡す
	bool media = false;

	static int64_t To90k(const Timestamp& t) {
		const int64_t scale = t.timescale ? t.timescale : 1;
		return t.value / scale * 90000 + t.value % scale * 90000 / scale;
	}

	void OnMpt(const MptSnapshot& s) {
		if (!media || s.package_id.size() < 2) return;
		std::vector<const TrackInfo*> tracks;
		for (const TrackInfo& t : s.tracks) {
			if (t.kind == TrackKind::Video || t.kind == TrackKind::Audio) tracks.push_back(&t);
		}
		Writer w;
		// package_id の下位 16 ビットはサービス識別
		w.u16(Read16(s.package_id.data() + s.package_id.size() - 2));
		w.u8(static_cast<unsigned>(tracks.size()));
		for (const TrackInfo* t : tracks) {
			w.u32(static_cast<uint32_t>(t->track_id));
			w.u8(t->kind == TrackKind::Video);
			w.u8(t->component_tag);
			w.u8(t->audio && t->audio->channel_layout == AudioChannelLayout::Channels22_2);
			w.u8(t->video ? t->video->video_transfer_characteristics.value_or(0) : 0);
		}
		Emit(KIND_MPT, w);
	}

	// アクセスユニットの時刻は MPU の提示時刻 (NTP) からの差なので、最初の
	// ユニットを起点にした通しの時刻にする(上流の demuxer.cpp と同じ)
	bool hasOrigin = false;
	uint64_t originNtp = 0;
	int64_t originPts = 0;

	void OnUnit(const detail::TimedAccessUnit& timed) {
		const AccessUnit& u = timed.unit;
		if (!media || u.codec == Codec::Ttml) return;
		if (!hasOrigin) {
			hasOrigin = true;
			originNtp = timed.source_ntp_raw;
			originPts = To90k(u.pts);
		}
		// NTP は 32.32 の固定小数点
		const int64_t delta = static_cast<int64_t>(timed.source_ntp_raw - originNtp);
		const int64_t base = (delta >> 32) * 90000 +
			static_cast<int64_t>((static_cast<uint64_t>(delta) & 0xFFFFFFFFu) * 90000 >> 32) - originPts;
		Writer w;
		w.u32(static_cast<uint32_t>(u.track_id));
		w.i64(base + To90k(u.pts));
		w.i64(base + To90k(u.dts));
		w.u8(u.random_access);
		w.bytes(u.data.data(), u.data.size());
		Emit(KIND_UNIT, w);
	}

	void OnSdt(const MhSdtSnapshot& s) {
		if (s.table_id != 0x9F) return; // 0x9F は自ストリーム
		Writer w;
		w.u16(s.original_network_id);
		w.u16(s.tlv_stream_id);
		w.u16(static_cast<unsigned>(s.services.size()));
		for (const ServiceDescriptionInfo& v : s.services) {
			w.u16(v.service_id);
			w.u8(v.service_type);
			w.u8(v.eit_schedule);
			w.u8(v.eit_present_following);
			w.u8(v.free_ca_mode);
			w.str(v.provider_name);
			w.str(v.service_name);
		}
		Emit(KIND_SDT, w);
	}

	void OnNit(const TlvNetworkInformation& n) {
		if (!n.current_next) return;
		Writer w;
		w.u16(n.network_id);
		std::string name;
		for (const TlvDescriptor& d : n.network_descriptors) {
			if (d.tag == 0x40) name.assign(d.payload.begin(), d.payload.end());
		}
		w.str(name);
		w.u16(static_cast<unsigned>(n.streams.size()));
		for (const TlvNetworkStream& t : n.streams) {
			w.u16(t.tlv_stream_id);
			w.u16(t.original_network_id);
			std::vector<uint8_t> list; // service_list_descriptor の本体はそのまま使える
			for (const TlvDescriptor& d : t.descriptors) {
				if (d.tag == 0x41) list.insert(list.end(), d.payload.begin(), d.payload.end());
			}
			w.bytes(list.data(), list.size());
		}
		Emit(KIND_NIT, w);
	}

	mmtsi_callback cb;
	void* opaque;
	Limits limits;
	std::map<std::pair<uint32_t, uint16_t>, uint64_t> trackIDs;
	std::vector<EventInfo> events;
	detail::CompressedIpParser ip;
	detail::TlvParser tlv;
};

} // namespace

extern "C" {

void* mmtsi_new(mmtsi_callback cb, void* opaque) {
	try { return new Parser(cb, opaque); } catch (...) { return nullptr; }
}

int mmtsi_push(void* parser, const uint8_t* data, size_t size) {
	try { static_cast<Parser*>(parser)->tlv.push(data, size); return 0; } catch (...) { return -1; }
}

void mmtsi_enable_media(void* parser) { static_cast<Parser*>(parser)->media = true; }

// HLG (BT.2020) の R'G'B' から SDR (BT.709) への 3D LUT。.cube の並び (R が最速) で
// size^3 * 3 個を書く。
void mmtsi_hlg_sdr_lut(float* out, size_t size) {
	const double last = static_cast<double>(size - 1);
	for (size_t b = 0; b < size; b++) for (size_t g = 0; g < size; g++) for (size_t r = 0; r < size; r++) {
		const HlgSdrRgb c = detail::map_hlg_sdr_prototype_rgb({r / last, g / last, b / last});
		*out++ = static_cast<float>(c.red);
		*out++ = static_cast<float>(c.green);
		*out++ = static_cast<float>(c.blue);
	}
}

void mmtsi_free(void* parser) { delete static_cast<Parser*>(parser); }

}
