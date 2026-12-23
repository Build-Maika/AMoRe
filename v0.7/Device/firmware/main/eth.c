/*
 * SPDX-License-Identifier: Apache-2.0
 * AMoRe v0.7 - 有線 LAN（固定IP）。ESP-KVM の components/kvm_net/ethernet.c をもとにした。
 */
#include "app.h"
#include "esp_attr.h"
#include "esp_check.h"
#include "esp_eth.h"
#include "esp_event.h"
#include "esp_log.h"
#include "esp_netif.h"
#include "sdkconfig.h"
#include "soc/lp_clkrst_reg.h"
#include "soc/soc.h"

static const char *TAG = "eth";
static volatile bool s_up;

/**
 * 再起動の前に Ethernet の回路をリセットする。ESP-IDF v6.1 は止めないため、受信したデータを
 * 次の起動のメモリーへ書き続ける（esp-idf #19085）。main/CMakeLists.txt の --wrap で呼ばれる。
 */
void __real_esp_restart_noos(void) __attribute__((noreturn));

IRAM_ATTR void __wrap_esp_restart_noos(void)
{
    SET_PERI_REG_MASK(LP_CLKRST_HP_SDMMC_EMAC_RST_CTRL_REG, LP_CLKRST_RST_EN_EMAC);
    CLEAR_PERI_REG_MASK(LP_CLKRST_HP_SDMMC_EMAC_RST_CTRL_REG, LP_CLKRST_RST_EN_EMAC);
    __real_esp_restart_noos();
}

static void on_event(void *arg, esp_event_base_t base, int32_t id, void *data)
{
    (void)arg;
    (void)base;
    if (id == ETHERNET_EVENT_CONNECTED) {
        esp_eth_handle_t eth = *(esp_eth_handle_t *)data;
        eth_speed_t speed = ETH_SPEED_10M;
        (void)esp_eth_ioctl(eth, ETH_CMD_G_SPEED, &speed);
        s_up = true;
        ESP_LOGI(TAG, "LAN がつながりました（%s Mbps）", speed == ETH_SPEED_100M ? "100" : "10");
    } else if (id == ETHERNET_EVENT_DISCONNECTED) {
        s_up = false;
        ESP_LOGW(TAG, "LAN が切れました");
    }
}

bool eth_link_up(void)
{
    return s_up;
}

esp_err_t eth_init(const settings_t *s)
{
    ESP_RETURN_ON_ERROR(esp_netif_init(), TAG, "netif");
    ESP_RETURN_ON_ERROR(esp_event_loop_create_default(), TAG, "event loop");

    eth_mac_config_t mac_config = ETH_MAC_DEFAULT_CONFIG();
    eth_phy_config_t phy_config = ETH_PHY_DEFAULT_CONFIG();
    phy_config.phy_addr = CONFIG_AMORE_ETH_PHY_ADDR;
    phy_config.reset_gpio_num = CONFIG_AMORE_ETH_PHY_RST_GPIO;

    eth_esp32_emac_config_t emac = ETH_ESP32_EMAC_DEFAULT_CONFIG();
    emac.interface = EMAC_DATA_INTERFACE_RMII;
    emac.clock_config.rmii.clock_mode = EMAC_CLK_EXT_IN;
    emac.clock_config.rmii.clock_gpio = CONFIG_AMORE_ETH_CLK_GPIO;
    emac.emac_dataif_gpio.rmii.tx_en_num = CONFIG_AMORE_ETH_TX_EN_GPIO;
    emac.emac_dataif_gpio.rmii.txd0_num = CONFIG_AMORE_ETH_TXD0_GPIO;
    emac.emac_dataif_gpio.rmii.txd1_num = CONFIG_AMORE_ETH_TXD1_GPIO;
    emac.emac_dataif_gpio.rmii.crs_dv_num = CONFIG_AMORE_ETH_CRS_DV_GPIO;
    emac.emac_dataif_gpio.rmii.rxd0_num = CONFIG_AMORE_ETH_RXD0_GPIO;
    emac.emac_dataif_gpio.rmii.rxd1_num = CONFIG_AMORE_ETH_RXD1_GPIO;
    emac.smi_gpio.mdc_num = CONFIG_AMORE_ETH_MDC_GPIO;
    emac.smi_gpio.mdio_num = CONFIG_AMORE_ETH_MDIO_GPIO;

    esp_eth_mac_t *mac = esp_eth_mac_new_esp32(&emac, &mac_config);
    ESP_RETURN_ON_FALSE(mac, ESP_FAIL, TAG, "mac");
    esp_eth_phy_t *phy = esp_eth_phy_new_generic(&phy_config);
    ESP_RETURN_ON_FALSE(phy, ESP_FAIL, TAG, "phy");
    esp_eth_config_t config = ETH_DEFAULT_CONFIG(mac, phy);
    esp_eth_handle_t eth = NULL;
    ESP_RETURN_ON_ERROR(esp_eth_driver_install(&config, &eth), TAG, "PHY が応答しません（基板の設定を確認）");

    esp_netif_config_t netif_cfg = ESP_NETIF_DEFAULT_ETH();
    esp_netif_t *netif = esp_netif_new(&netif_cfg);
    ESP_RETURN_ON_FALSE(netif, ESP_FAIL, TAG, "netif");
    ESP_RETURN_ON_ERROR(esp_netif_attach(netif, esp_eth_new_netif_glue(eth)), TAG, "attach");
    ESP_RETURN_ON_ERROR(esp_event_handler_register(ETH_EVENT, ESP_EVENT_ANY_ID, on_event, NULL), TAG, "event");

    esp_netif_ip_info_t ip = {0};
    ESP_RETURN_ON_ERROR(esp_netif_str_to_ip4(s->ip, &ip.ip), TAG, "ip");
    ESP_RETURN_ON_ERROR(esp_netif_str_to_ip4(s->mask, &ip.netmask), TAG, "mask");
    if (s->gw[0]) {
        ESP_RETURN_ON_ERROR(esp_netif_str_to_ip4(s->gw, &ip.gw), TAG, "gw");
    }
    (void)esp_netif_dhcpc_stop(netif);
    ESP_RETURN_ON_ERROR(esp_netif_set_ip_info(netif, &ip), TAG, "set ip");
    ESP_LOGI(TAG, "IP アドレス %s", s->ip);
    return esp_eth_start(eth);
}
