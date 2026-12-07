if [ -d /opt/agent-data ]; then
    case ":${PATH:-}:" in
        *:/opt/agent-data/tools/bin:*) ;;
        *) export PATH="${PATH:+$PATH:}/opt/agent-data/tools/bin" ;;
    esac
fi
