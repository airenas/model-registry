version?=dev
image?=airenas/mr-sync:$(version)
# platforms?=linux/arm64,linux/amd64
platforms?=linux/amd64
############################################
docker/build: 
	cd ./../../ && docker buildx build --load --platform $(platforms) -t $(image) --build-arg BUILD_VERSION=$(version) -f build/mr-sync/Dockerfile .
.PHONY: docker/build
docker/push:
	cd ./../../ && docker buildx build --push --platform $(platforms) -t $(image) --build-arg BUILD_VERSION=$(version) -f build/mr-sync/Dockerfile .
.PHONY: docker/push
############################################
.EXPORT_ALL_VARIABLES:
