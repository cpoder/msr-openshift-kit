# Application image = MSR base image + the profile's packages and data seed.
# Built by `msrkit deploy`. BASE_IMAGE and RUN_AS come from the profile (MSR_BASE_IMAGE, MSR_RUN_AS).
ARG BASE_IMAGE
FROM ${BASE_IMAGE}
ARG RUN_AS=1724
USER 0
COPY --chown=${RUN_AS}:0 packages/ /opt/webmethods/IntegrationServer/packages/
COPY --chown=${RUN_AS}:0 data/ /data-seed/
# group 0 gets the owner's rights, so the image also runs under OpenShift's arbitrary UIDs
RUN chmod -R g=u /data-seed /opt/webmethods/IntegrationServer/packages
USER ${RUN_AS}
