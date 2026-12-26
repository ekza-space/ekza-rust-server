FROM scratch
COPY --chmod=0555 arena-node-linux-amd64 /arena_node
ENV HOST=0.0.0.0 PORT=3001 DATA_DIR=/data
USER 10001:10001
EXPOSE 3001
ENTRYPOINT ["/arena_node"]
