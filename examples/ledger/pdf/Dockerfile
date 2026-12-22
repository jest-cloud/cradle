FROM node@sha256:deb5d6677935319519001805859a80efb24b45a7e9e291f574809f3b938eba6f
WORKDIR /srv
COPY --chown=node:node . .
USER node
CMD ["node", "server.cjs"]
