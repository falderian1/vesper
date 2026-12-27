# bash completion for vesper
_vesper() {
    local cur prev opts
    COMPREPLY=()
    cur="${COMP_WORDS[COMP_CWORD]}"
    prev="${COMP_WORDS[COMP_CWORD-1]}"
    opts="-h --help -V --version --config --cwd -d --command -e --geometry --fullscreen --title --class --app-id --check-config --restore --daemon -s --session --list-sessions --kill-session --rename-session --new-session"
    case "$prev" in
        --config|-d|--cwd|-e|--command|--geometry|--title|--class|--app-id|-s|--session|--kill-session|--rename-session)
            if [[ "$prev" == "d"* || "$prev" == "--cwd" ]]; then
                COMPREPLY=($(compgen -d -- "$cur"))
            else
                COMPREPLY=($(compgen -f -- "$cur"))
            fi
            return 0
            ;;
    esac
    COMPREPLY=($(compgen -W "$opts" -- "$cur"))
}
complete -F _vesper vesper
