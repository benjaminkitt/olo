# How the agents' stand-ins read what reaches them, as the real programs do (sourced by each: `. reads.sh`).
#
# Claude Code (2.1.332) and Codex ask their terminal for the mouse: presses, drags and every move of the pointer
# (DEC modes 1000, 1002, 1003), reported in SGR form (1006), and for their keys by the kitty keyboard protocol;
# Antigravity asks for neither. A stand-in that asks for none of it hid a bug for three days: in Rex the pointer
# crossing such a pane made its waiting question "the person's" (2026-11-27). So a stand-in asks for what its
# agent asks (`asks_for_the_mouse`). Keep each question's events in order in RECORD, including pointer
# reports, and record which row Return chose. RECORD.mouse still counts reports at the prompt too.
asks_for_the_mouse() { printf '\033[?1000h\033[?1002h\033[?1003h\033[?1006h\033[>1u'; }
# All three draw on a screen of their own (the alternate screen: nothing of them in the terminal's history).
full_screen() { printf '\033[?1049h\033[?2004h'; trap 'printf "\033[<u\033[?1006l\033[?1003l\033[?1002l\033[?1000l\033[?2004l\033[?1049l"' EXIT; }

# One key or report, whole: into `got` (an escape sequence without its ESC, with `esc` true).
one() {
	esc=false got=
	IFS= read -rsn1 got || return 1
	[ "$got" = $'\e' ] || return 0
	esc=true got=
	local c
	while IFS= read -rsn1 -t 0.2 c; do
		got=$got$c
		[[ $got = O ]] && continue
		case $c in [A-Za-z~]) break ;; esac
	done
}

# A paste may contain newlines. None of them submits the field or answers a question.
pasted() {
	paste=
	while one; do
		case $esc$got in
		'true[201~') return 0 ;;
		true*) paste+=$'\e'$got ;;
		false) paste+=$'\n' ;;
		*) paste+=$got ;;
		esac
	done
	return 1
}

# Arrow keys move the mark. Codex 0.180 and Claude Code 2.1.358
# leave it in place through a wheel step or drag. In Claude Code
# a click on No declines on release. No sits just above the footer
# and the cursor rests on the blank line below the footer.
question() {
	local which=$1 rows=$2 footer=$3 mark=$4 column=$5 chosen=1 next height release= click=${6:-}
	local press='^\[<0;[0-9]+;([0-9]+)M$'
	printf 'question:[%s]\n' "$which" >> "$out"
	asking "$which"
	while one; do
		next=$chosen
		case $esc$got in
		'true[<'*)
			echo "$got" >> "$out.mouse"
			printf 'mouse:[%s]\n' "$got" >> "$out"
			if [[ -n $release && $got == "$release" ]]; then
				printf 'selection:[%d]\nanswer:[click]\n' "$rows" >> "$out"
				return
			fi
			release=
			if [[ -n $click && $got =~ $press ]]; then
				height=${LINES:-0}
				if [[ -t 0 ]]; then read -r height _ < <(stty size); fi
				if [[ $click == press ]]; then
					next=$((10#${BASH_REMATCH[1]} - height + footer + rows + 1))
				elif (( 10#${BASH_REMATCH[1]} == height - footer - 1 )); then
					release=${got%M}m
				fi
			fi ;;
		'true[200~') pasted || return 1; echo 'paste' >> "$out" ;;
		true | 'true[27u' | 'true[27;'*) echo 'answer:[esc]' >> "$out"; return ;;
		true*)
			printf 'key:[esc%s]\n' "$got" >> "$out"
			case $got in
			'[A' | 'OA') next=$((chosen - 1)) ;;
			'[B' | 'OB') next=$((chosen + 1)) ;;
			esac ;;
		false) printf 'selection:[%d]\nanswer:[]\n' "$chosen" >> "$out"; return ;;
		false[[:cntrl:]]) printf 'key:[%s]\n' "$(printf '%s' "$got" | od -An -tx1 | tr -d ' ')" >> "$out" ;;
		*) printf 'answer:[%s]\n' "$got" >> "$out"; return ;;
		esac
		if (( next != chosen && next >= 1 && next <= rows )); then
			printf '\0337\033[%dA\033[%dG \0338\0337\033[%dA\033[%dG%s\0338' \
				"$((rows + footer + 1 - chosen))" "$column" "$((rows + footer + 1 - next))" "$column" "$mark"
			chosen=$next
		fi
	done
}

# A line typed at its prompt, into `line` (reports of the mouse read away).
told() {
	line=
	while one; do
		case $esc$got in
		'true[<'*) echo "$got" >> "$out.mouse" ;;
		'true[200~') pasted || return 1; line+=$paste ;;
		true*) ;;
		false) return ;;
		*) line=$line$got ;;
		esac
	done
}
