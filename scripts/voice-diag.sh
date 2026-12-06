#!/bin/sh
# YaJarvis standard voice diagnostics v6: metadata only, bounded flash writes, no audio/text capture.
set -u
export LC_ALL=C
umask 077
D=/data/opt/jarvisd/voice-diag
SELF="$D/voice-diag.sh"
RUN=/tmp/jarvis-voice-diag
PID="$RUN/pid"
LOG="$D/events.log"
CAP=262144
J=/tmp/jarvisd/jarvisd.log
M=/data/quasar/daemons_logs/mediad.log
P=/proc/asound/card0/pcm0p/sub0/status
boot=$(cat /proc/sys/kernel/random/boot_id 2>/dev/null || echo unknown)
stamp() { read -r up rest </proc/uptime; printf 'boot=%s up=%s utc=%s' "$boot" "$up" "$(date -u +%Y-%m-%dT%H:%M:%SZ)"; }
running() { [ -s "$PID" ] && kill -0 "$(cat "$PID")" 2>/dev/null && tr '\000' ' ' <"/proc/$(cat "$PID")/cmdline" 2>/dev/null | grep -q 'voice-diag.sh run'; }
# Source text is never persisted. Emit only enumerated event names and allowlisted scalar fields.
filter() {
  awk -v src="$1" -v stamp="$2" '
  function safe(k,v) {
    if(k ~ /^(trace|turn|onset|elapsed_ms|core_queue_ms|interval_ms|received_ms|sent_capture_ms|trimmed_ms|overflow_ms|queue_ms|max_queue_ms|rtp_mic_queue_ms|rtp_mic_max_ms|rtp_mic_trimmed_ms|arrival_elapsed_ms|decode_elapsed_ms|arrival_since_vad_ms|jitter_decode_ms|target_buffer_ms|since_vad_ms|core_to_player_ms|local_activity_age_ms|core_trimmed_ms|core_max_queue_ms|tcp_candidates|udp_candidates|socks_attempts|socks_successes|socks_failures|socks_timeouts|total_ms|init_ready_ms|ready_paused_ms|paused_playing_ms|packets|samples|padding)$/)
      return v ~ /^([0-9]+|Some\([0-9]+\)|None)$/;
    if(k ~ /^(rms|peak|quiet_samples|above_75|above_220|clipped|frames|heard_frames|background|received_samples|blocked_samples|enqueued_samples|dropped_samples|bot_fragments|bot_chars|drained_samples|muted_samples|written_samples|rate|granule|capture_samples|padding_samples|pending_tools|encoded_bytes|encoded_packets|muted_frames|user_chars)$/) return v ~ /^[0-9]+$/;
    if(k ~ /^(journal_turn|previous_turn|previous_chars|event_seq|suppressed|quiet_ms|idle_limit_ms|effective_idle_ms|activity_age_ms|input_age_ms|transcript_age_ms|transcript_gap_ms|bot_age_ms|voice_age_ms|ready_age_ms)$/)
      return v ~ /^([0-9]+|Some\([0-9]+\)|None)$/;
    if(k ~ /^(turn_complete|ui_waiting|speaking|muted|close_requested|stop_requested|close_after_reply|answered|stop_match|pending_command)$/) return v ~ /^(true|false)$/;
    if(k=="boost_db") return v ~ /^-?[0-9]+$/;
    if(k=="kind") return v ~ /^(speech_started|speech_stopped|response_started|response_finished|output_started|output_stopped|output_cleared|input_transcript_complete|native_result_failed|closed|working|bot|heard|error|local_speech_started|local_speech_stopped|listening|thinking|speaking_start|speaking_end|ended)$/;
    if(k=="reason") return v ~ /^(provider_speech_started|provider_output_started|barge_in|close_requested|capture_lost|session_stopped|command_pre_mute|local_command|say_failed|quiet_tail|playback_drop|wake_interrupt|no_turn|provider_complete|bot_age_threshold|append_existing|silent_timeout|idle_timeout|ready|after_reply|interrupt|resume|other|tool_work|voice_output|idle|command|stop|error|false_wake|alice)$/;
    if(k=="native_phase") return v ~ /^(listening|user_speech|thinking|speaking|tool|tool_result|recovery)$/;
    if(k ~ /^(active|started|idle_timer|hold|final_fragment)$/) return v ~ /^(true|false)$/;
    if(k=="mode") return v ~ /^(native|classic)$/;
    if(k=="proxy" || k=="tcp_only" || k=="early") return v ~ /^(true|false)$/;
    if(k=="state") return v ~ /^(ok|Connecting|Connected|Checking|Failed|Disconnected|Closed|New|Completed)$/;
    if(k=="outcome") return v ~ /^(ok|error|failed|timeout)$/;
    if(k=="stage") return v ~ /^(ready|mic_clock|core_summary|provider_input_transcript|input_transcript|first_voiced_rtp|core_pcm|playback_dispatch|provider_vad_stop|vad_stop|provider_response_start|provider_output_start|response_start|output_start|signaling|peer|ice|ice_dtls|wake|capture|response_finished|play_begin|play_end|play_interrupt|play_packet|local_vad|native_state|event_type|mic_compaction|mic_capture_start|mic_raw_level|mic_core_level|mic_sent_level|mic_rtp_level|mic_local_vad|core_event|rtc_boundary|barge_hold|barge_resume|output_counters|output_summary|player_counters|output_pcm_level|play_pcm_level|opus_packet_summary|session_end|rtc_event|rtc_event_budget|rtc_event_summary|local_vad_edge|turn_fragment|turn_complete|dialog_wait|dialog_end|command_candidate|command_settled|dialog_transition)$/;
    if(k=="label") return v ~ /^(wake|volume|tts)$/;
    if(k=="type") return v ~ /^(unknown|error)$/ || (v ~ /^(session|response|delegation|input_audio_buffer|output_audio_buffer|input_transcript|output_transcript|conversation|rate_limits|input_audio|output_audio)\.[a-z0-9_.]+$/ && length(v)<=80);
    return 0
  }
  {
    event=""; ts="";
    if ($1 ~ /^[0-9][0-9][0-9][0-9][\/-][0-9][0-9][\/-][0-9][0-9]$/ && $2 ~ /^[0-9][0-9]:[0-9][0-9]:[0-9][0-9](\.[0-9]+)?$/) ts=$1 "T" $2;
    if(src=="jarvis") {
      msg=$0; if(ts!="") sub(/^[^ ]+ [^ ]+ /,"",msg);
      if(msg ~ /^voice_latency trace=[0-9]+ /) event="voice_latency";
      else if(msg ~ /^chatgpt_voice_connect stage=/) event="connect";
      else if(msg ~ /^ChatGPT: звук RTP:/) {
        # Only numeric fields in known fixed-format summary.
        n=0; count=split(msg,parts," "); for(i=1;i<=count;i++){x=parts[i];gsub(/[^0-9]/,"",x);if(x!="") a[++n]=x}
        if(n==7) {print stamp,"src=jarvis event=rtp_summary packets=" a[1],"late=" a[2],"concealed=" a[3],"rebuffer=" a[4],"buffer_ms=" a[5],"pcm_dropped=" a[6],"max_gap_ms=" a[7]}
        next
      }
    } else if(src=="mediad") {
      # Retain voice player identity only as short process-local mark; no request IDs.
      lower=tolower($0); mark=""; extra="";
      if(match($0,/mark=[A-Za-z0-9]+/)){mark=substr($0,RSTART+5,RLENGTH-5);if(length(mark)>12)mark=""}
      if(ts=="" && match($0,/[0-9][0-9]:[0-9][0-9]:[0-9][0-9]\.[0-9]+/)) ts=substr($0,RSTART,RLENGTH);
      if(lower ~ /type=voice command=stream_data( |$)/ && mark!=""){
        chunks_by_mark[mark]++; if(!(mark in first))first[mark]=ts; last[mark]=ts; next
      }
      if(lower ~ /type=voice command=stream_data_end( |$)/) event="voice_stream_end";
      else if(lower ~ /\[voice / && lower ~ /state changed from gst_state_/) {
        event="voice_gst_state";
        if(match($0,/GST_STATE_[A-Z]+ to GST_STATE_[A-Z]+/)){
          v=substr($0,RSTART,RLENGTH);split(v,a," to ");extra=" from=" a[1] " to=" a[2]
        }
      } else if(lower ~ /\[voice / && lower ~ /notification: (start|end|stopped)/) {
        if(lower ~ /notification: start/)event="voice_started";
        else if(lower ~ /notification: stopped/)event="voice_stopped";
        else event="voice_ended";
      } else if(lower ~ /volume for player "voice" is set to /){
        event="voice_volume";
        if(match($0,/is set to [0-9]+(\.[0-9]+)?/))extra=" volume=" substr($0,RSTART+10,RLENGTH-10)
      } else if(lower ~ /\[voice / && lower ~ /audioclient created/){
        event="voice_created";
        if(match($0,/"mute":[ ]*[01]/)){v=substr($0,RSTART,RLENGTH);sub(/^.*:/,"",v);gsub(/ /,"",v);extra=extra " mute=" v}
        if(match($0,/"volume":[ ]*[0-9]+(\.[0-9]+)?/)){v=substr($0,RSTART,RLENGTH);sub(/^.*:/,"",v);gsub(/ /,"",v);extra=extra " volume=" v}
      } else if(lower ~ /underrun|overrun|xrun/) event="audio_xrun";
      else if(lower ~ /player|voice|alsa|pcm|ogg|opus/ && lower ~ /error|fail/) event="audio_error";
      if(event!="" && mark!="")extra=extra " player_mark=" mark;
      if(event!=""){print stamp " src=mediad event=" event " source_time=" ts " source_clock=utc" extra}
      next;
    }
    if(event=="") next;
    line=stamp " src=" src " event=" event;
    if(ts!="") line=line " source_time=" ts " source_clock=" (src=="jarvis"?"local":"utc");
    for(i=1;i<=NF;i++) {
      p=index($i,"="); if(!p) continue;
      k=substr($i,1,p-1); v=substr($i,p+1);
      if(safe(k,v)) line=line " " k "=" v
    }
    print line
  }
  END {
    if(src=="mediad")for(m in chunks_by_mark) print stamp " src=mediad event=voice_stream_data player_mark=" m " chunks=" chunks_by_mark[m] " first=" first[m] " last=" last[m] " source_clock=utc"
  }'
}
# cursor stored only in RAM. Capture existing tail on startup, reset on truncate/rotation.
collect() {
  file=$1; source=$2; cursor="$RUN/$source.cursor"
  [ -f "$file" ] || return 0
  set -- $(ls -iln "$file" 2>/dev/null)
  [ "$#" -ge 6 ] || return 0
  inode=$1; size=$6
  case "$size" in *[!0-9]*|'') return 0;; esac
  oldinode=0; offset=0
  if [ -f "$cursor" ]; then read -r oldinode offset <"$cursor" || :; fi
  replay=0
  if [ "$inode" != "$oldinode" ] || [ "$size" -lt "$offset" ]; then
    replay=1
    # Recover unread tail of the immediately previous rotated firmware log if present.
    if [ "$oldinode" != 0 ] && [ -f "$file.1" ]; then
      set -- $(ls -iln "$file.1" 2>/dev/null)
      if [ "$#" -ge 6 ] && [ "$1" = "$oldinode" ] && [ "$6" -gt "$offset" ]; then
        tail -c "+$((offset+1))" "$file.1" 2>/dev/null | filter "$source" "$(stamp)" >>"$RUN/batch"
      fi
    fi
    offset=0
    [ "$size" -le 131072 ] || offset=$((size-131072))
    printf '%s src=%s event=source_reset\n' "$(stamp)" "$source" >>"$RUN/batch"
  fi
  [ "$size" -gt "$offset" ] || return 0
  # Read only new bytes. The scratch file is in RAM, never copied to persistent storage.
  tail -c "+$((offset+1))" "$file" >"$RUN/chunk" 2>/dev/null || return 0
  bytes=$(wc -c <"$RUN/chunk")
  # Do not consume a partial last line; retry it on the next poll.
  complete=$(awk '{n+=length($0)+1} END{print n+0}' "$RUN/chunk")
  if [ "$complete" -gt "$bytes" ]; then
    # awk counts bytes in this BusyBox build; discard unfinished final record.
    tailpart=$(tail -n 1 "$RUN/chunk" | wc -c)
    consumed=$((bytes-tailpart))
    if [ "$consumed" -gt 0 ]; then head -c "$consumed" "$RUN/chunk" | filter "$source" "$(stamp) replay=$replay" >>"$RUN/batch"; fi
  else
    consumed=$bytes
    filter "$source" "$(stamp) replay=$replay" <"$RUN/chunk" >>"$RUN/batch"
  fi
  printf '%s %s\n' "$inode" "$((offset+consumed))" >"$cursor"
  : >"$RUN/chunk"
}
sample() {
  alsa=$(awk '
    /^closed$/ {print "state=closed"; exit}
    $1=="state:" && $2 ~ /^(OPEN|SETUP|PREPARED|RUNNING|XRUN|DRAINING|PAUSED|SUSPENDED|DISCONNECTED)$/ {printf "state=%s ",$2}
    $1 ~ /^(hw_ptr:|appl_ptr:|delay:|avail:|avail_max:|owner_pid:)$/ && $2 ~ /^-?[0-9]+$/ {k=$1;sub(/:$/,"",k);printf "%s=%s ",k,$2}
    END{printf "\n"}' "$P" 2>/dev/null)
  [ -n "$alsa" ] || alsa=state=unavailable
  # Only sample when active or when playback state changes; no idle flash spam.
  if [ "$active" = 1 ] || [ "$alsa" != "$lastalsa" ]; then
    printf '%s src=alsa event=pcm_status %s\n' "$(stamp)" "$alsa" >>"$RUN/batch"
  fi
  lastalsa=$alsa
  if [ "$active" = 1 ] && [ "$((tick%4))" -eq 0 ]; then
    mixer=$(amixer get Master 2>/dev/null | awk '/Front Left: Playback/ {v=$4; p=$5; gsub(/[^0-9]/,"",p); if(v ~ /^[0-9]+$/ && p ~ /^[0-9]+$/)printf "master_raw=%s master_pct=%s",v,p; exit}')
    [ -z "$mixer" ] || printf '%s src=alsa event=mixer %s\n' "$(stamp)" "$mixer" >>"$RUN/batch"
    params=$(awk '$1 ~ /^(rate:|channels:|period_size:|buffer_size:)$/ && $2 ~ /^[0-9]+$/ {k=$1;sub(/:$/,"",k);printf "%s=%s ",k,$2}' "${P%/status}/hw_params" 2>/dev/null)
    [ -z "$params" ] || printf '%s src=alsa event=pcm_params %s\n' "$(stamp)" "$params" >>"$RUN/batch"
  fi
}
flush() {
  [ -s "$RUN/batch" ] || return 0
  size=0; [ ! -f "$LOG" ] || size=$(wc -c <"$LOG")
  add=$(wc -c <"$RUN/batch")
  # On low disk, stop persistent logging rather than filling shared flash.
  free=$(df -k "$D" | awk 'END{print $4}')
  case "$free" in *[!0-9]*|'') : >"$RUN/batch"; return 0;; esac
  if [ "$free" -lt 25600 ]; then : >"$RUN/batch"; return 0; fi
  if [ "$((size+add))" -gt "$CAP" ]; then
    [ ! -f "$LOG.2" ] || mv -f "$LOG.2" "$LOG.3"
    [ ! -f "$LOG.1" ] || mv -f "$LOG.1" "$LOG.2"
    [ ! -f "$LOG" ] || mv -f "$LOG" "$LOG.1"
  fi
  if [ "$add" -gt "$CAP" ]; then tail -c "$CAP" "$RUN/batch" >>"$LOG"; else cat "$RUN/batch" >>"$LOG"; fi
  : >"$RUN/batch"
}
run() {
  mkdir -p "$RUN" "$D"; chmod 700 "$RUN" "$D"
  : >"$RUN/batch"; lastalsa=""; active=0; tick=0; last_event=0
  printf '%s src=collector event=start version=5 mode=classic\n' "$(stamp)" >>"$RUN/batch"
  trap 'flush; exit 0' TERM INT
  while [ -x "$SELF" ] && [ ! -f "$D/disabled" ]; do
    before=$(wc -c <"$RUN/batch")
    collect "$J" jarvis; collect "$M" mediad
    read -r up rest </proc/uptime
    now=${up%%.*}
    # Only new records activate sampling; idle sessions do not fill the flash.
    state=$(tail -c "+$((before+1))" "$RUN/batch" 2>/dev/null | grep 'src=jarvis event=voice_latency' | tail -n 1)
    case "$state" in
      *stage=session_end*) active=0; last_event=0;;
      *stage=*) active=1; last_event=$now;;
    esac
    if [ "$((now-last_event))" -gt 4 ]; then active=0; fi
    sample
    tick=$((tick+1))
    if [ "$active" = 1 ] && [ "$((tick%8))" -eq 0 ]; then
      read -r l1 l5 l15 rest </proc/loadavg
      mem=$(awk '/^MemAvailable:/{print $2}' /proc/meminfo)
      printf '%s src=os event=resources load1=%s mem_available_kb=%s\n' "$(stamp)" "$l1" "$mem" >>"$RUN/batch"
    fi
    if [ "$((tick%10))" -eq 0 ] || [ "$(wc -c <"$RUN/batch")" -ge 32768 ]; then flush; fi
    if [ "$active" = 1 ]; then usleep 500000; else sleep 2; fi
  done
  flush
}
case "${1:-}" in
  start) mkdir -p "$RUN"; chmod 700 "$RUN"; [ ! -f "$D/disabled" ] || exit 0; running && exit 0; start-stop-daemon -S -b -m -p "$PID" -x /bin/sh -- "$SELF" run ;;
  run) run ;;
  stop) running && kill "$(cat "$PID")" || : ;;
  status) if running; then echo running; else echo stopped; fi; ls -ln "$LOG"* 2>/dev/null || : ;;
  filter-test) filter "$2" test ;;
  *) echo 'usage: voice-diag.sh start|stop|status' >&2; exit 2 ;;
esac
